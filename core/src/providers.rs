//! The provider table: where a model runs, in which wire format, and which environment variable holds its key.
//! Every address and variable name comes from the provider's own documentation, read on 2026-11-24. The sources are
//! listed in `docs/PROVIDERS.md`. A key is read from the environment at the moment of a request and is stored nowhere.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::fs;

pub struct Provider {
    /// The name the commands take, for example `penelope provider use groq`.
    pub name: &'static str,
    pub label: &'static str,
    /// `openai` (chat completions), `anthropic` (Messages API) or `claude-cli` (the official claude command).
    pub kind: &'static str,
    /// Base address. The `openai` kind adds `/chat/completions`, the `anthropic` kind adds `/v1/messages`.
    pub base: &'static str,
    /// Name of the environment variable with the key. Empty when the provider takes no key.
    pub key_env: &'static str,
    /// True when requests work without a key, as with a model server on this PC.
    pub key_optional: bool,
    /// One model name from the provider's documentation, as an example.
    pub model: &'static str,
    pub note: &'static str,
}

/// The part of an Alibaba address that stands for the workspace of the account.
pub const WORKSPACE: &str = "{WorkspaceId}";

pub const TABLE: &[Provider] = &[
    Provider { name: "claude-cli", label: "Claude subscription", kind: "claude-cli", base: "", key_env: "", key_optional: true, model: "sonnet",
               note: "the official claude command with its own login, no key" },
    Provider { name: "anthropic", label: "Anthropic API", kind: "anthropic", base: "https://api.anthropic.com", key_env: "ANTHROPIC_API_KEY", key_optional: false,
               model: "claude-opus-5-5", note: "Messages API with tool use, claude-haiku-5-5 is the smaller model" },
    Provider { name: "openai", label: "OpenAI", kind: "openai", base: "https://api.openai.com/v1", key_env: "OPENAI_API_KEY", key_optional: false,
               model: "gpt-6.2-astra", note: "chat completions" },
    Provider { name: "laertes", label: "Laertes models with your plan", kind: "laertes", base: "", key_env: "LAERTES_API_KEY", key_optional: false,
               model: "deepseek-v4.1-flash", note: "the Laertes model gateway with the key of penelope cloud login, tokens count against the plan; the families Nostos, Tiresias, Utis, Aiolos, Argos, Klea, Telemach and Proteus are in training and refused" },
    Provider { name: "perplexity", label: "Perplexity", kind: "openai", base: "https://api.perplexity.ai", key_env: "PERPLEXITY_API_KEY", key_optional: false,
               model: "sonar-pro", note: "search answers, OpenAI-compatible chat completions" },
    Provider { name: "cohere", label: "Cohere", kind: "openai", base: "https://api.cohere.ai/compatibility/v1", key_env: "COHERE_API_KEY", key_optional: false,
               model: "command-r-plus", note: "the OpenAI compatibility endpoint of Cohere" },
    Provider { name: "deepinfra", label: "DeepInfra", kind: "openai", base: "https://api.deepinfra.com/v1/openai", key_env: "DEEPINFRA_API_KEY", key_optional: false,
               model: "meta-llama/Llama-3.3-70B-Instruct", note: "open-weight models" },
    Provider { name: "nebius", label: "Nebius AI Studio", kind: "openai", base: "https://api.studio.nebius.ai/v1", key_env: "NEBIUS_API_KEY", key_optional: false,
               model: "meta-llama/Llama-3.3-70B-Instruct", note: "open-weight models" },
    Provider { name: "novita", label: "Novita AI", kind: "openai", base: "https://api.novita.ai/v3/openai", key_env: "NOVITA_API_KEY", key_optional: false,
               model: "meta-llama/llama-3.3-70b-instruct", note: "open-weight models" },
    Provider { name: "hyperbolic", label: "Hyperbolic", kind: "openai", base: "https://api.hyperbolic.xyz/v1", key_env: "HYPERBOLIC_API_KEY", key_optional: false,
               model: "meta-llama/Llama-3.3-70B-Instruct", note: "open-weight models" },
    Provider { name: "lambda", label: "Lambda Inference", kind: "openai", base: "https://api.lambdalabs.com/v1", key_env: "LAMBDA_API_KEY", key_optional: false,
               model: "llama3.3-70b-instruct-fp8", note: "Lambda's inference API" },
    Provider { name: "sambanova", label: "SambaNova", kind: "openai", base: "https://api.sambanova.ai/v1", key_env: "SAMBANOVA_API_KEY", key_optional: false,
               model: "Meta-Llama-3.3-70B-Instruct", note: "fast open-weight inference" },
    Provider { name: "nous", label: "Nous Research", kind: "openai", base: "https://inference-api.nousresearch.com/v1", key_env: "NOUS_API_KEY", key_optional: false,
               model: "Hermes-3-Llama-3.1-70B", note: "Hermes models, OpenAI-compatible" },
    Provider { name: "github-models", label: "GitHub Models", kind: "openai", base: "https://models.inference.ai.azure.com", key_env: "GITHUB_TOKEN", key_optional: false,
               model: "gpt-4o", note: "a GitHub token with the models scope; rate limited by plan" },
    Provider { name: "openrouter", label: "OpenRouter", kind: "openai", base: "https://openrouter.ai/api/v1", key_env: "OPENROUTER_API_KEY", key_optional: false,
               model: "openai/gpt-5.2", note: "one key for models of many providers" },
    Provider { name: "alibaba-token-plan", label: "Alibaba Cloud Token Plan (Singapore)", kind: "openai",
               base: "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1", key_env: "DASHSCOPE_API_KEY", key_optional: false,
               model: "qwen4-max", note: "Token Plan subscription key (DashScope sp-key), no workspace ID needed" },
    Provider { name: "alibaba-coding-plan", label: "Alibaba Cloud Coding Plan (Intl)", kind: "openai",
               base: "https://coding-intl.dashscope.aliyuncs.com/v1", key_env: "DASHSCOPE_API_KEY", key_optional: false,
               model: "qwen4-max", note: "Coding Plan subscription key (DashScope sp-key), no workspace ID needed" },
    Provider { name: "alibaba-intl", label: "Alibaba Cloud Model Studio, Singapore", kind: "openai",
               base: "https://{WorkspaceId}.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1", key_env: "DASHSCOPE_API_KEY", key_optional: false,
               model: "qwen4-max", note: "Qwen models, needs --workspace ID, the key belongs to this region" },
    Provider { name: "alibaba-cn", label: "Alibaba Cloud Model Studio, Beijing", kind: "openai",
               base: "https://{WorkspaceId}.cn-beijing.maas.aliyuncs.com/compatible-mode/v1", key_env: "DASHSCOPE_API_KEY", key_optional: false,
               model: "qwen4-max", note: "Qwen models in mainland China, needs --workspace ID, the key belongs to this region" },
    Provider { name: "deepseek", label: "DeepSeek", kind: "openai", base: "https://api.deepseek.com", key_env: "DEEPSEEK_API_KEY", key_optional: false,
               model: "deepseek-flash", note: "the address has no /v1 part" },
    Provider { name: "mistral", label: "Mistral", kind: "openai", base: "https://api.mistral.ai/v1", key_env: "MISTRAL_API_KEY", key_optional: false,
               model: "mistral-large-latest", note: "chat completions" },
    Provider { name: "groq", label: "Groq", kind: "openai", base: "https://api.groq.com/openai/v1", key_env: "GROQ_API_KEY", key_optional: false,
               model: "llama-3.3-70b-versatile", note: "rejects the fields logprobs, logit_bias and messages[].name" },
    Provider { name: "together", label: "Together AI", kind: "openai", base: "https://api.together.ai/v1", key_env: "TOGETHER_API_KEY", key_optional: false,
               model: "MiniMaxAI/MiniMax-M3.1-Flash", note: "open-weight models" },
    Provider { name: "fireworks", label: "Fireworks AI", kind: "openai", base: "https://api.fireworks.ai/inference/v1", key_env: "FIREWORKS_API_KEY", key_optional: false,
               model: "accounts/fireworks/models/glm-5p3-flash", note: "model names start with accounts/fireworks/models/" },
    Provider { name: "gemini", label: "Google Gemini", kind: "openai", base: "https://generativelanguage.googleapis.com/v1beta/openai", key_env: "GEMINI_API_KEY",
               key_optional: false, model: "gemini-4-hydrogen", note: "the OpenAI-compatible address of the Gemini API" },
    Provider { name: "xai", label: "xAI", kind: "openai", base: "https://api.x.ai/v1", key_env: "XAI_API_KEY", key_optional: false,
               model: "grok-4.7", note: "the documentation calls chat completions legacy" },
    Provider { name: "cerebras", label: "Cerebras", kind: "openai", base: "https://api.cerebras.ai/v1", key_env: "CEREBRAS_API_KEY", key_optional: false,
               model: "qwen-3.8-27b", note: "chat completions" },
    Provider { name: "moonshot", label: "Moonshot (Kimi), international", kind: "openai", base: "https://api.moonshot.ai/v1", key_env: "MOONSHOT_API_KEY", key_optional: false,
               model: "kimi-k3.1-pro", note: "Kimi models" },
    Provider { name: "moonshot-cn", label: "Moonshot (Kimi), mainland China", kind: "openai", base: "https://api.moonshot.cn/v1", key_env: "MOONSHOT_API_KEY", key_optional: false,
               model: "kimi-k3.1-pro", note: "Kimi models, the address for mainland China" },
    Provider { name: "zhipu", label: "Zhipu (GLM), international as Z.ai", kind: "openai", base: "https://api.z.ai/api/paas/v4", key_env: "ZAI_API_KEY", key_optional: false,
               model: "glm-5.3", note: "GLM models" },
    Provider { name: "zhipu-cn", label: "Zhipu (GLM), mainland China", kind: "openai", base: "https://open.bigmodel.cn/api/paas/v4", key_env: "ZAI_API_KEY", key_optional: false,
               model: "glm-5.3", note: "GLM models, the address for mainland China" },
    Provider { name: "huggingface", label: "Hugging Face inference router", kind: "openai", base: "https://router.huggingface.co/v1", key_env: "HF_TOKEN", key_optional: false,
               model: "deepseek-ai/DeepSeek-V4.1-Flash", note: "chat only, a suffix :fastest or :cheapest picks the provider" },
    Provider { name: "opencode", label: "OpenCode Go", kind: "openai", base: "https://opencode.ai/zen/go/v1", key_env: "OPENCODE_API_KEY",
               key_optional: false, model: "mimo-v2.6-flash", note: "one key for many models; Penelope sends the x-opencode-session header" },
    Provider { name: "ollama", label: "Ollama on this PC", kind: "openai", base: "http://localhost:11434/v1", key_env: "", key_optional: true,
               model: "qwen3:8b", note: "local, Ollama ignores the key" },
    Provider { name: "lmstudio", label: "LM Studio on this PC", kind: "openai", base: "http://localhost:1234/v1", key_env: "LM_API_TOKEN", key_optional: true,
               model: "ibm/granite-4-micro", note: "local, the token counts only when the server asks for one" },
    Provider { name: "llamacpp", label: "llama.cpp server on this PC", kind: "openai", base: "http://localhost:9931/v1", key_env: "LLAMA_API_KEY", key_optional: true,
               model: "gpt-3.5-turbo", note: "local, tool calls need the server flag --jinja, the key counts only with --api-key" },
    Provider { name: "vllm", label: "vLLM on this PC", kind: "openai", base: "http://localhost:8000/v1", key_env: "VLLM_API_KEY", key_optional: true,
               model: "Qwen/Qwen2.5-1.5B-Instruct", note: "local, tool calls need --enable-auto-tool-choice and --tool-call-parser" },
];

pub fn get(name: &str) -> Option<&'static Provider> {
    TABLE.iter().find(|p| p.name == name)
}

/// Resolves Triangle local worker slots (`local:utis`, `local:telemach`, `local:nostos`) into local
/// OpenAI-compatible model descriptors so headless/cluster runs can route directly to local endpoints.
pub fn triangle_local_slot(spec: &str) -> Option<Value> {
    match spec.trim().to_ascii_lowercase().as_str() {
        "local:utis" => Some(serde_json::json!({
            "kind": "openai",
            "base_url": "http://localhost:11434/v1",
            "model": "laertes/utis:0.6b",
            "slot": "local:utis",
            "stateless_budget": 1024,
        })),
        "local:telemach" => Some(serde_json::json!({
            "kind": "openai",
            "base_url": "http://localhost:11434/v1",
            "model": "laertes/telemach:1.5b",
            "slot": "local:telemach",
            "stateless_budget": 4096,
        })),
        "local:nostos" => Some(serde_json::json!({
            "kind": "openai",
            "base_url": "http://localhost:11434/v1",
            "model": "laertes/nostos:0.6b",
            "slot": "local:nostos",
            "stateless_budget": 1024,
        })),
        _ => None,
    }
}

/// Resolves a configured model value if it names a local Triangle slot (`local:utis|telemach|nostos`),
/// ONLY when no explicit `base_url` is already provided (never clobbering 11435/11436 or cloud fallbacks).
pub fn resolve_local_slot(model: &Value) -> Option<Value> {
    if model["base_url"].as_str().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        return None;
    }
    for candidate in [model["slot"].as_str(), model["model"].as_str()].into_iter().flatten() {
        if let Some(slot) = triangle_local_slot(candidate) {
            return Some(slot);
        }
    }
    None
}

/// The table entry a model setting belongs to: same kind and same address. An Alibaba address matches with any workspace.
pub fn of(model: &Value) -> Option<&'static Provider> {
    if is_gateway(model) {
        return get("laertes");
    }
    let kind = model["kind"].as_str().unwrap_or("claude-cli");
    if kind == "claude-cli" {
        return get("claude-cli");
    }
    let base = model["base_url"].as_str().unwrap_or("").trim_end_matches('/');
    TABLE.iter().find(|p| p.kind == kind && match p.base.split_once(WORKSPACE) {
        Some((head, tail)) => base.starts_with(head) && base.ends_with(tail) && base.len() > head.len() + tail.len(),
        None => p.base == base,
    })
}

/// True if a text can be the name of an environment variable. A pasted key holds a dash or starts with lower case
/// letters in every key format the privacy filter knows, so it fails this check and never reaches `config.json`.
pub fn is_env_name(text: &str) -> bool {
    !text.is_empty() && text.len() <= 64 && text.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !text.starts_with(|c: char| c.is_ascii_digit())
}

/// A friendly label for a model whose name is a slug. The crew panel shows this instead of `claude-haiku-5-5`.
pub fn known_label(model: &str) -> Option<&'static str> {
    match model.trim().to_lowercase().as_str() {
        "fable" => Some("Fable"),
        "claude-fable-5-2" => Some("Fable 5.2"),
        "haiku" => Some("Haiku"),
        "sonnet" => Some("Sonnet"),
        "opus" => Some("Opus"),
        "claude-haiku-5-5" => Some("Haiku 5.5"),
        "claude-sonnet-5-6" => Some("Sonnet 5.6"),
        "claude-sonnet-5-5" => Some("Sonnet 5.5"),
        "claude-opus-5-6" => Some("Opus 5.6"),
        "claude-opus-5-5" => Some("Opus 5.5"),
        "mimo-v2.6-flash" => Some("MiMo V2.6 Flash"),
        "deepseek-v4.1-flash" => Some("DeepSeek V4.1 Flash"),
        "deepseek-v4.1-flash-1017" => Some("DeepSeek V4.1 Flash (1017)"),
        "deepseek-v4.1-flash-1214" => Some("DeepSeek V4.1 Flash (1214)"),
        "deepseek-v4-pro" => Some("DeepSeek V4 Pro"),
        "glm-5.4" => Some("GLM-5.4"),
        "glm-5.3-flash" => Some("GLM-5.3 Flash"),
        "glm-5.3" => Some("GLM-5.3"),
        "qwen3.8-flash" => Some("Qwen3.8 Flash"),
        "kimi-k3" => Some("Kimi K3"),
        _ => None,
    }
}

/// A list price in dollars per million tokens for a model family whose public list we know. Used only when
/// `provider use` writes a setting and the settings folder has no price for that name yet. A subscription price is
/// still a proposal, not a bill.
pub fn known_price(model: &str) -> Option<(f64, f64)> {
    let m = model.to_lowercase();
    let mut best: Option<(usize, f64, f64)> = None;
    // Anthropic list prices in USD per MTok, read 2026-12-22 on https://platform.claude.com/docs/en/about-claude/pricing
    // (Haiku 5.5 at prompts up to 100k tokens; above that 0.5 and 2.5). A name that is not listed has no price here.
    for (name, i, o) in [("claude-fable-5-2", 8.0, 40.0), ("claude-fable-5-1", 10.0, 50.0), ("claude-fable-5", 10.0, 50.0), ("fable", 8.0, 40.0),
                         ("claude-opus-5-6", 4.0, 20.0), ("claude-sonnet-5-6", 2.0, 10.0),
                         ("claude-sonnet-5-5", 2.0, 10.0), ("claude-haiku-5-5", 0.1, 0.5),
                         ("mimo-v2.6", 0.14, 0.28), ("deepseek-v4.1", 0.15, 0.6),
                         ("glm-5.3", 0.2, 0.8), ("qwen3.8", 0.2, 0.6), ("kimi-k3", 0.6, 2.5), ("sonnet", 2.0, 10.0),
                         // Older families keep their own list prices; the longest matching name wins.
                         ("claude-opus-5-5", 4.0, 20.0), ("claude-opus-5", 5.0, 25.0), ("claude-opus-4-5", 5.0, 25.0),
                         ("claude-opus-4-6", 5.0, 25.0), ("claude-opus-4-7", 5.0, 25.0), ("claude-opus-4-8", 5.0, 25.0),
                         ("claude-opus-4", 15.0, 75.0),
                         ("claude-sonnet-5", 2.0, 10.0), ("claude-sonnet-4", 3.0, 15.0), ("claude-haiku-4", 1.0, 5.0),
                         ("opus", 4.0, 20.0), ("haiku", 0.1, 0.5)] {
        if m.contains(name) && best.map(|(l, _, _)| name.len() > l).unwrap_or(true) {
            best = Some((name.len(), i, o));
        }
    }
    best.map(|(_, i, o)| (i, o))
}

/// True for a setting that sends its requests to the Laertes model gateway (`"gateway": "laertes"`).
pub fn is_gateway(model: &Value) -> bool {
    model["gateway"].as_str() == Some("laertes") && model["kind"].as_str() == Some("openai")
}

/// A gateway setting with the address of the backend put in at the time of the request. The stored `base_url` is
/// ignored, so a config of a cloned repository cannot send the Laertes key to another host.
pub fn gateway_setting(model: &Value) -> Result<Value, String> {
    let mut resolved = model.clone();
    resolved["base_url"] = json!(crate::cloud::gateway_base()?);
    Ok(resolved)
}

/// The key of a model setting, read from the environment variable it names. Empty when none is named or set.
/// A gateway setting takes the Laertes key or the agent token of a hosted server (`cloud::gateway_key`).
pub fn key(model: &Value) -> String {
    if is_gateway(model) {
        return crate::cloud::gateway_key().unwrap_or_default();
    }
    // The environment wins for one session; a stored login is the fallback.
    if let Some(v) = model["api_key_env"].as_str().filter(|n| is_env_name(n)).and_then(|n| std::env::var(n).ok()) {
        if !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }
    of(model).map(|p| crate::auth::get(p.name)).unwrap_or_default()
}

/// The state of a provider for the table and `doctor`: the environment first, then a stored login.
pub fn state_of(p: &Provider) -> &'static str {
    if p.name == "laertes" {
        return if crate::cloud::gateway_key().is_some() { "key set" } else { "no key" };
    }
    let env = key_state(p.key_env, p.key_optional);
    if env == "key set" || env == "no key needed" || env == "no key, optional" {
        return env;
    }
    if crate::auth::has(p.name) { "stored" } else { env }
}

/// True when Penelope can reach the provider now: a key in the environment or the keyring, or the Claude command with
/// its own login. A local server (`no key, optional`) counts only after it answered, so the caller decides that one.
pub fn connected(p: &Provider) -> bool {
    match p.kind {
        "laertes" => crate::cloud::gateway_key().is_some(),
        "claude-cli" => crate::config::which("claude").is_some(),
        _ => matches!(state_of(p), "key set" | "stored"),
    }
}

/// "key set" or "no key" for one variable name. The value itself is never returned.
pub fn key_state(key_env: &str, optional: bool) -> &'static str {
    if key_env.is_empty() {
        return "no key needed";
    }
    match std::env::var(key_env) {
        Ok(v) if !v.trim().is_empty() => "key set",
        _ if optional => "no key, optional",
        _ => "no key",
    }
}

/// The table as text: one row per provider with the state of its key.
pub fn list(ctx: &Ctx) -> String {
    let mut out = format!("{} providers\n\n", TABLE.len());
    for p in TABLE {
        out.push_str(&format!("{:<14} {:<10} {}\n", p.name, p.kind, state_of(p)));
        out.push_str(&format!("  key     {}\n", if p.key_env.is_empty() { "none needed".to_string() } else { p.key_env.to_string() }));
        let address = if p.name == "laertes" { crate::cloud::gateway_base().unwrap_or_else(|e| e) }
            else if p.base.is_empty() { "the claude command".to_string() } else { p.base.to_string() };
        out.push_str(&format!("  address {}\n", address));
        out.push_str(&format!("  example {} · {}\n", p.model, p.note));
    }
    out.push_str("\nIn use here:\n");
    for role in ["main", "weak", "scout"] {
        let m = &ctx.cfg[role];
        out.push_str(&format!("  {:<6} {} · {} · {}\n", role, m["model"].as_str().unwrap_or("?"),
                              m["kind"].as_str().unwrap_or("?"), m["effort"].as_str().unwrap_or("no effort")));
    }
    for (role, _) in crate::route::ROLES.iter().filter(|(r, _)| !matches!(*r, "lead" | "scout" | "condenser" | "judge" | "worker" | "tool" | "router" | "filter")) {
        let m = &ctx.cfg["roles"][role];
        if m["model"].is_string() {
            out.push_str(&format!("  {:<6} {} · {} · {}\n", role, m["model"].as_str().unwrap_or("?"),
                                  m["kind"].as_str().unwrap_or("?"), m["effort"].as_str().unwrap_or("no effort")));
        }
    }
    out.push_str("\n/model chooses a model. /providers connects a provider. /model → r sets the model of a role.\n");
    out
}

/// The model setting for one provider. `workspace` fills the workspace part of an Alibaba address.
pub fn setting(p: &Provider, model: Option<&str>, workspace: Option<&str>, base_url: Option<&str>) -> Result<Value, String> {
    let model = model.filter(|m| !m.trim().is_empty()).unwrap_or(p.model).trim();
    if let Some(slot) = triangle_local_slot(model) {
        return Ok(slot);
    }
    if p.kind == "claude-cli" {
        let mut v = json!({"kind": "claude-cli", "model": model});
        let level = default_effort(p.name, model);
        if !level.is_empty() { v["effort"] = json!(level); }
        if let Some(label) = known_label(model) {
            v["label"] = json!(label);
        }
        return Ok(v);
    }
    if p.kind == "laertes" {
        // A family name stays a family in training, shown in gold and refused before a request. Any other name is a
        // model of the gateway; its address is put in again at every request (`gateway_setting`).
        if let Some(family) = crate::crew::family_of(&json!({"model": model})) {
            return Ok(json!({"kind": "laertes", "family": family, "model": model, "label": format!("{} 1", family)}));
        }
        return Ok(json!({"kind": "openai", "gateway": "laertes", "base_url": crate::cloud::gateway_base()?, "model": model,
                         "api_key_env": p.key_env}));
    }
    let base = match (base_url.map(|b| b.trim().trim_end_matches('/')), p.base.contains(WORKSPACE)) {
        (Some(b), _) if b.starts_with("http://") || b.starts_with("https://") => b.to_string(),
        (Some(_), _) => return Err("NOT set. An address starts with http:// or https://.".to_string()),
        (None, true) => match workspace.map(str::trim).filter(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')) {
            Some(w) => p.base.replace(WORKSPACE, w),
            None => return Err(format!("NOT set. The address of {} holds the workspace of your account: {}. Give it with --workspace ID. \
The console of Model Studio shows the ID in the column API Host.", p.name, p.base)),
        },
        (None, false) => p.base.to_string(),
    };
    let mut v = json!({"kind": p.kind, "base_url": base, "model": model, "api_key_env": p.key_env});
    let level = default_effort(p.name, model);
    if !level.is_empty() { v["effort"] = json!(level); }
    if let Some(label) = known_label(model) {
        v["label"] = json!(label);
    }
    if base.contains("opencode.ai") {
        v["headers"] = json!({"x-opencode-session": "penelope"});
    }
    if p.key_env.is_empty() {
        v.as_object_mut().unwrap().remove("api_key_env");
    }
    Ok(v)
}

/// `penelope provider use NAME [--role R] [--model M] [--workspace ID] [--base-url URL]`: writes one model setting to
/// `config.json`. The file gets the name of the key variable and no key.
pub fn use_provider(ctx: &mut Ctx, args: &[String]) -> String {
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str);
    for f in ["--role", "--model", "--workspace", "--base-url"] {
        if let Some(i) = args.iter().position(|a| a == f) {
            if args.get(i + 1).map(|v| v.is_empty() || v.starts_with("--")).unwrap_or(true) {
                return format!("NOT set. {} needs a value.", f);
            }
        }
    }
    let Some(name) = args.first().filter(|a| !a.starts_with("--")) else {
        return "NOT set. Name a provider: penelope provider use NAME. penelope providers lists the names.".to_string();
    };
    if name.as_str() == "laertes" && !crate::cloud::server_enabled() {
        return crate::cloud::NOT_ACTIVE.to_string();
    }
    let role = flag("--role").unwrap_or("main");
    if name.as_str() == "auto" { return use_auto(ctx, role); }
    let Some(p) = get(name) else {
        return format!("NOT set. No provider {} in the table. penelope providers lists the {} names.", name, TABLE.len());
    };
    let slot = match role {
        "main" | "lead" => "main".to_string(),
        "weak" | "condenser" => "weak".to_string(),
        "scout" => "scout".to_string(),
        r if crate::route::role_names().contains(&r) => format!("roles.{}", r),
        _ => return format!("NOT set. The role is main, weak, scout or one of: {}.", crate::route::role_names().join(", ")),
    };
    let mut value = match setting(p, flag("--model"), flag("--workspace"), flag("--base-url")) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // A Haiku without this mark is the old default and counts as AUTO (`workers::settle`).
    if slot != "main" && p.kind == "claude-cli" { value["pinned"] = json!(true); }
    if is_gateway(&value) {
        value["headers"] = json!({"X-Laertes-Role": role});          // the usage page of the account groups by it
    }
    if let Some(name) = slot.strip_prefix("roles.") {
        if !ctx.cfg["roles"].is_object() {
            ctx.cfg["roles"] = json!({});
        }
        ctx.cfg["roles"][name] = value.clone();
    } else {
        ctx.cfg[&slot] = value.clone();
    }
    // A known list price makes the euro report useful from the first call. An explicit price of the user wins.
    if let Some((input, output)) = known_price(value["model"].as_str().unwrap_or("")) {
        let key = value["model"].as_str().unwrap_or("");
        if ctx.cfg["prices"][key].is_null() {
            if !ctx.cfg["prices"].is_object() {
                ctx.cfg["prices"] = json!({});
            }
            ctx.cfg["prices"][key] = json!([input, output]);
        }
    }
    let top_key = if slot.starts_with("roles.") { "roles" } else { slot.as_str() };
    if let Err(e) = crate::config::save_keys(ctx, &[top_key, "prices"]) {
        return format!("NOT set. cannot write config.json: {}", e);
    }
    let chosen = value["model"].as_str().unwrap_or("?");
    let known = models(p.name);
    let alias = p.name == "claude-cli" && ["sonnet", "opus", "haiku", "fable"].contains(&chosen);
    let warning = if !known.is_empty() && !alias && !known.iter().any(|m| m.id == chosen) && chosen != p.model {
        format!(" Warning: {} is not in the model list Penelope knows for {}; it is set anyway because providers add models.", chosen, p.name)
    } else { String::new() };
    format!("set: {} model {} on {} ({}, {}). Key: {}{}.{}", role, chosen, p.name, p.kind,
            value["base_url"].as_str().unwrap_or("the claude command"), state_of(p),
            if p.key_env.is_empty() { String::new() } else { format!(" in {}", p.key_env) }, warning)
}

/// `provider use auto --role weak`: Penelope takes the cheapest connected model that fits, for each piece of work.
fn use_auto(ctx: &mut Ctx, role: &str) -> String {
    let slot = match role {
        "main" | "lead" => return "NOT set. The main model is your choice; auto is for weak, scout and the roles.".to_string(),
        "weak" | "condenser" => vec!["weak"],
        "scout" => vec!["scout"],
        r if crate::route::role_names().contains(&r) => vec!["roles", r],
        _ => return format!("NOT set. The role is weak, scout or one of: {}.", crate::route::role_names().join(", ")),
    };
    if slot[0] == "roles" && !ctx.cfg["roles"].is_object() { ctx.cfg["roles"] = json!({}); }
    let place = if slot.len() == 2 { &mut ctx.cfg["roles"][slot[1]] } else { &mut ctx.cfg[slot[0]] };
    *place = json!({"model": "auto"});
    crate::workers::settle(ctx);
    if let Err(e) = crate::config::save_paths(ctx, &[&slot]) { return format!("NOT set. cannot write config.json: {}", e); }
    let now = if slot.len() == 2 { &ctx.cfg["roles"][slot[1]] } else { &ctx.cfg[slot[0]] };
    format!("set: {} is AUTO, the cheapest connected model that fits. Now: {}.", role, now["model"].as_str().unwrap_or("the main model"))
}

/// One exact model name, its display name and the effort levels the provider accepts.
pub struct Model {
    pub id: &'static str,
    pub label: &'static str,
    pub efforts: &'static [&'static str],
}

const CLAUDE_MODELS: &[Model] = &[
    Model { id: "claude-fable-5-2", label: "Claude Fable 5.2", efforts: &["low", "medium", "high", "max"] },
    Model { id: "claude-opus-5-6", label: "Claude Opus 5.6", efforts: &["low", "medium", "high", "max"] },
    Model { id: "claude-opus-5-5", label: "Claude Opus 5.5", efforts: &["low", "medium", "high", "max"] },
    Model { id: "claude-sonnet-5-6", label: "Claude Sonnet 5.6", efforts: &["low", "medium", "high", "max"] },
    Model { id: "claude-sonnet-5-5", label: "Claude Sonnet 5.5", efforts: &["low", "medium", "high", "max"] },
    Model { id: "claude-haiku-5-5", label: "Claude Haiku 5.5", efforts: &["low", "medium", "high", "max"] },
];

const OPENCODE_MODELS: &[Model] = &[
    Model { id: "deepseek-v4.1-flash", label: "DeepSeek V4.1 Flash 1017", efforts: &["low", "high", "max"] },
    Model { id: "deepseek-v4-pro", label: "DeepSeek V4 Pro", efforts: &["high", "max"] },
    Model { id: "glm-5.3", label: "GLM-5.3", efforts: &["low", "high", "max"] },
    Model { id: "glm-5.3-flash", label: "GLM-5.3 Flash", efforts: &["low", "high", "max"] },
    Model { id: "grok-4.7", label: "Grok 4.7", efforts: &["low", "medium", "high", "xhigh"] },
    Model { id: "muse-ember-1.1", label: "Muse Ember 1.1", efforts: &["minimal", "low", "medium", "high", "xhigh"] },
    Model { id: "muse-spark-1.3-contributor", label: "Muse Spark 1.3 (deprecated, use Muse Ember 1.1)", efforts: &["minimal", "low", "medium", "high", "xhigh"] },
    Model { id: "gpt-6-luna", label: "GPT-6 Luna", efforts: &["none", "low", "medium", "high", "xhigh", "max"] },
    Model { id: "gpt-5.6-luna", label: "GPT-5.6 Luna", efforts: &["none", "low", "medium", "high", "xhigh", "max"] },
    Model { id: "claude-haiku-5-5", label: "Claude Haiku 5.5", efforts: &["low", "medium", "high", "xhigh", "max"] },
    Model { id: "kimi-k3", label: "Kimi K3", efforts: &["max"] },
    Model { id: "kimi-k3.1-pro", label: "Kimi K3.1 Pro", efforts: &["low", "high", "max"] },
    Model { id: "kimi-k2.7-code", label: "Kimi K2.7 Code", efforts: &[] },
    Model { id: "minimax-m3.1-flash", label: "MiniMax M3.1 Flash", efforts: &["low", "medium", "high", "xhigh", "max"] },
    Model { id: "minimax-m3", label: "MiniMax M3", efforts: &[] },
    Model { id: "mimo-v2.6-flash", label: "MiMo V2.6 Flash", efforts: &[] },
    Model { id: "mimo-v2.6-pro", label: "MiMo V2.6 Pro", efforts: &[] },
    Model { id: "qwen4-max", label: "Qwen4 Max", efforts: &["low", "high", "xhigh"] },
    Model { id: "qwen3.8-max", label: "Qwen3.8 Max", efforts: &["low", "medium", "xhigh"] },
    Model { id: "qwen3.8-flash", label: "Qwen3.8 Flash", efforts: &["low", "medium", "xhigh"] },
    Model { id: "qwen3.7-plus", label: "Qwen3.7 Plus", efforts: &[] },
    Model { id: "gemini-4-argon", label: "Gemini 4 Argon", efforts: &["low", "medium", "high"] },
    Model { id: "gemini-decision-1", label: "Gemini Decision 1", efforts: &[] },
    Model { id: "gpt-6-luna-decision", label: "GPT-6 Luna Decision", efforts: &[] },
    Model { id: "step-5-preview", label: "Step 5 Preview", efforts: &["low", "medium", "high"] },
    Model { id: "hy4", label: "Hy4", efforts: &["none", "high"] },
    Model { id: "hy4-preview", label: "Hy4 Preview", efforts: &["none", "high"] },
    Model { id: "hy3", label: "Hy3", efforts: &["none", "low", "high"] },
    Model { id: "longcat-2.5", label: "LongCat 2.5", efforts: &[] },
    Model { id: "jev-1.14", label: "Jev 1.14", efforts: &[] },
];

/// The exact model list of a provider, when Penelope knows more than the one example in the table.
pub fn models(provider: &str) -> &'static [Model] {
    match provider {
        "claude-cli" | "anthropic" => CLAUDE_MODELS,
        "opencode" => OPENCODE_MODELS,
        _ => &[],
    }
}

/// The effort levels the Claude models accept. Claude 5 and Claude 4.6+ take adaptive thinking; older models
/// have no `output_config.effort` field and get none.
const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "max"];
/// The levels of the OpenAI reasoning models. A model that is not a reasoning model has no `reasoning_effort`.
const OPENAI_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// The levels native DeepSeek accepts; `medium` and `minimal` are rejected.
const DEEPSEEK_EFFORTS: &[&str] = &["low", "high", "max"];
/// The levels of GLM-5.2 and later, of Kimi K3 and later, and of the Qwen families.
const GLM_EFFORTS: &[&str] = &["low", "high", "max"];
const KIMI_EFFORTS: &[&str] = &["low", "high", "max"];
const QWEN4_EFFORTS: &[&str] = &["low", "high", "xhigh"];
const QWEN38_EFFORTS: &[&str] = &["low", "medium", "xhigh"];
const GROK_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];
const GEMINI_EFFORTS: &[&str] = &["low", "medium", "high"];

fn claude_efforts(model: &str) -> &'static [&'static str] {
    if let Some(m) = CLAUDE_MODELS.iter().find(|m| m.id == model) {
        return m.efforts;
    }
    if matches!(model, "sonnet" | "opus" | "haiku") {
        return CLAUDE_EFFORTS;
    }
    let version: Vec<u32> = model.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse().ok()).collect();
    let major = version.first().copied().unwrap_or(0);
    let minor = version.get(1).copied().unwrap_or(0);
    if major >= 5 || (major == 4 && minor >= 6) { CLAUDE_EFFORTS } else { &[] }
}

fn openai_efforts(model: &str) -> &'static [&'static str] {
    let m = model.rsplit('/').next().unwrap_or(model).to_lowercase();
    let reasoning = ["gpt-5", "gpt-6", "o1", "o3", "o4", "codex"].iter().any(|p| m.starts_with(p));
    if reasoning { OPENAI_EFFORTS } else { &[] }
}

/// The effort levels of a model that a router such as OpenRouter passes through. The vendor prefix is dropped first.
fn routed_efforts(model: &str) -> &'static [&'static str] {
    let m = model.rsplit('/').next().unwrap_or(model).to_lowercase();
    if m.starts_with("claude") { return claude_efforts(&m); }
    if m.starts_with("deepseek") { return DEEPSEEK_EFFORTS; }
    if m.starts_with("qwen4") { return QWEN4_EFFORTS; }
    if m.starts_with("qwen3.8") { return QWEN38_EFFORTS; }
    if m.starts_with("glm-5") { return GLM_EFFORTS; }
    if m.starts_with("kimi-k3") { return KIMI_EFFORTS; }
    if m.starts_with("grok-4") { return GROK_EFFORTS; }
    if m.starts_with("gemini-4") { return GEMINI_EFFORTS; }
    if m.starts_with("minimax-m3") { return OPENAI_EFFORTS; }
    openai_efforts(&m)
}

/// Alibaba serves its own Qwen models and those of DeepSeek and Z.ai. Its page on deep thinking names low, high and max
/// for the last two (read on 25.12.2026).
fn alibaba_efforts(model: &str) -> &'static [&'static str] {
    let m = model.to_lowercase();
    if m.starts_with("qwen4") { return QWEN4_EFFORTS; }
    if m.starts_with("qwen3.8") { return QWEN38_EFFORTS; }
    if m.starts_with("deepseek-v4") { return DEEPSEEK_EFFORTS; }
    if m.starts_with("glm-5") { return GLM_EFFORTS; }
    &[]
}

/// The efforts one model accepts. Empty means the model has no effort field; Penelope then sends none.
pub fn efforts(provider: &str, model: &str) -> &'static [&'static str] {
    match provider {
        "claude-cli" | "anthropic" => claude_efforts(model),
        "opencode" => models("opencode").iter().find(|m| m.id == model).map(|m| m.efforts).unwrap_or(&[]),
        "openai" => openai_efforts(model),
        "openrouter" => routed_efforts(model),
        "deepseek" => DEEPSEEK_EFFORTS,
        "alibaba-intl" | "alibaba-token-plan" | "alibaba-coding-plan" | "alibaba-cn" => alibaba_efforts(model),
        "zhipu" | "zhipu-cn" => if model.to_lowercase().starts_with("glm-5") { GLM_EFFORTS } else { &[] },
        "moonshot" | "moonshot-cn" => if model.to_lowercase().starts_with("kimi-k3") { KIMI_EFFORTS } else { &[] },
        "xai" => if model.to_lowercase().starts_with("grok-4") { GROK_EFFORTS } else { &[] },
        "gemini" => if model.to_lowercase().starts_with("gemini-4") { GEMINI_EFFORTS } else { &[] },
        _ => &[],
    }
}

/// True when the model's provider has an effort field. Every caller checks this before it sends one.
pub fn supports_effort(provider: &str, model: &str) -> bool {
    !efforts(provider, model).is_empty()
}

/// `level` as the model takes it: itself when listed or when the model lists none, else the nearest one, upward on a tie.
pub fn nearest_effort<'a>(provider: &str, model: &str, level: &'a str) -> &'a str {
    const ORDER: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    let rank = |l: &str| ORDER.iter().position(|o| *o == l);
    let list = efforts(provider, model);
    let Some(want) = rank(level).filter(|_| !list.contains(&level)) else { return level };
    list.iter().filter_map(|e| rank(e).map(|r| (r.abs_diff(want), r < want, *e))).min().map_or(level, |(_, _, e)| e)
}

/// The first effort to use when a model is chosen. Empty when the model has no effort field.
pub fn default_effort(provider: &str, model: &str) -> &'static str {
    let list = efforts(provider, model);
    if list.contains(&"high") { "high" } else { list.first().copied().unwrap_or("") }
}

/// One model as a provider reports it. The lists are strings because they come from the wire, not from a static table.
#[derive(Clone, Debug, Default)]
pub struct ModelInfo {
    pub id: String,
    pub label: String,
    pub efforts: Vec<String>,
}

fn model_file(ctx: &Ctx, provider: &str) -> std::path::PathBuf {
    let safe: String = provider.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    ctx.root.join("models").join(format!("{}.json", safe))
}

fn info(value: &Value) -> Option<ModelInfo> {
    if let Some(id) = value.as_str() {
        return Some(ModelInfo { id: id.to_string(), label: id.to_string(), efforts: Vec::new() });
    }
    let id = value["id"].as_str().or_else(|| value["name"].as_str()).or_else(|| value["model"].as_str())?.trim_start_matches("models/");
    let label = value["name"].as_str().or_else(|| value["display_name"].as_str()).unwrap_or(id);
    let mut efforts: Vec<String> = value["capabilities"]["reasoning"]["effort"].as_array()
        .or_else(|| value["efforts"].as_array()).map(|a| a.iter().filter_map(|e| e.as_str().map(String::from)).collect()).unwrap_or_default();
    if efforts.is_empty() { efforts = efforts_of_static(value["owned_by"].as_str().unwrap_or(""), id).iter().map(|e| e.to_string()).collect(); }
    Some(ModelInfo { id: id.to_string(), label: label.to_string(), efforts })
}

/// True when `id` is a model of `provider`: in the static table, the provider's example model, or the cached list in
/// `models/PROVIDER.json` under any of `roots`.
pub fn model_known(provider: &str, id: &str, roots: &[std::path::PathBuf]) -> bool {
    if models(provider).iter().any(|m| m.id == id) || get(provider).map(|p| p.model == id).unwrap_or(false) {
        return true;
    }
    let safe: String = provider.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    roots.iter().any(|root| {
        let v: Value = fs::read_to_string(root.join("models").join(format!("{}.json", safe))).ok()
            .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        v["models"].as_array().map(|a| a.iter().filter_map(info).any(|m| m.id == id)).unwrap_or(false)
    })
}

/// The cached list. It is shown at once when the model screen opens, while the provider is asked in the background.
pub fn cached_models(ctx: &Ctx, provider: &str) -> Vec<ModelInfo> {
    cached_models_at(ctx, provider).0
}

/// The cached list and the time it was fetched, in seconds since 1970.
pub(crate) fn cached_models_at(ctx: &Ctx, provider: &str) -> (Vec<ModelInfo>, u64) {
    let v: Value = fs::read_to_string(model_file(ctx, provider)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    (v["models"].as_array().map(|a| a.iter().filter_map(info).collect()).unwrap_or_default(), v["at"].as_u64().unwrap_or(0))
}

pub(crate) fn save_models(ctx: &Ctx, provider: &str, list: &[ModelInfo]) {
    let path = model_file(ctx, provider);
    if let Some(dir) = path.parent() { let _ = fs::create_dir_all(dir); }
    let models: Vec<Value> = list.iter().map(|m| json!({"id": m.id, "label": m.label, "efforts": m.efforts})).collect();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let _ = fs::write(path, serde_json::to_string_pretty(&json!({"provider": provider, "at": now, "models": models})).unwrap());
}

/// The static catalog as `ModelInfo`, for the Claude command, for a provider without a list endpoint, and as fallback.
pub fn static_models(provider: &str) -> Vec<ModelInfo> {
    let list = models(provider);
    if !list.is_empty() {
        return list.iter().map(|m| ModelInfo { id: m.id.to_string(), label: m.label.to_string(), efforts: m.efforts.iter().map(|e| e.to_string()).collect() }).collect();
    }
    // Without a key and a workspace nobody can ask Model Studio for its list, so the well-known ones stand here.
    let more: &[&str] = if matches!(provider, "alibaba-intl" | "alibaba-cn") {
        &["qwen4-max", "qwen3.8-max", "glm-5.4", "deepseek-v4.1-flash", "deepseek-v4-pro"]
    } else { &[] };
    get(provider).map(|p| std::iter::once(p.model).chain(more.iter().copied().filter(|m| *m != p.model)).map(|id| ModelInfo {
        id: id.to_string(), label: known_label(id).unwrap_or(id).to_string(),
        efforts: efforts(provider, id).iter().map(|e| e.to_string()).collect(),
    }).collect()).unwrap_or_default()
}

pub(crate) fn chat_model(provider: &str, value: &Value, id: &str) -> bool {
    if let Some(kind) = value["type"].as_str() { if kind != "chat" && kind != "model" { return false; } }
    let lower = id.to_lowercase();
    let skip = ["embedding", "embed-", "embed_", "tts", "whisper", "dall-e", "moderation", "transcribe", "speech", "sora", "image-", "-image", "-video", "audio-",
                "davinci", "babbage", "curie", "ada-", "text-"];
    if provider != "ollama" && skip.iter().any(|s| lower.contains(s)) { return false; }
    true
}

/// Asks the provider for its chat models. OpenAI-compatible endpoints answer at `/models`, Anthropic at `/v1/models`,
/// the claude command names the models of its login.
/// The answer is cached; a failure leaves the last cached list or the static catalog in place.
pub fn fetch_models(ctx: &Ctx, provider: &str, model: &Value) -> Result<Vec<ModelInfo>, String> {
    if provider == "claude-cli" { return crate::models::fetch_claude(ctx); }
    let Some(p) = get(provider) else { return Err(format!("no provider named {}", provider)) };
    let gateway = if p.name == "laertes" { Some(crate::cloud::gateway_base()?) } else { None };
    let base = gateway.as_deref().unwrap_or_else(|| model["base_url"].as_str().filter(|b| !b.trim().is_empty()).unwrap_or(p.base)).trim_end_matches('/');
    if base.is_empty() || base.contains(WORKSPACE) { return Err(format!("{} has no usable base address", provider)); }
    let key = if gateway.is_some() { crate::cloud::gateway_key().unwrap_or_default() } else { key(model) };
    let anthropic = p.kind == "anthropic";
    let url = if anthropic {
        if base.ends_with("/v1") { format!("{}/models", base) } else { format!("{}/v1/models", base) }
    } else { format!("{}/models", base) };
    let mut req = crate::net::agent(15).get(&url);
    if !key.is_empty() {
        req = if anthropic { req.set("x-api-key", &key) } else { req.set("Authorization", &format!("Bearer {}", key)) };
    }
    if anthropic { req = req.set("anthropic-version", crate::llm::ANTHROPIC_VERSION); }
    if let Some(extra) = model["headers"].as_object() {
        for (name, value) in extra { if let Some(v) = value.as_str() { req = req.set(name, v); } }
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => return Err(format!("{} answered {} {}", provider, code, r.status_text())),
        Err(e) => return Err(format!("no answer from {}: {}", provider, e)),
    };
    let v = resp.into_json::<Value>().map_err(|e| format!("{} sent no JSON model list: {}", provider, e))?;
    let items = v["data"].as_array().or_else(|| v["models"].as_array()).or_else(|| v["data"]["models"].as_array())
        .cloned().ok_or_else(|| format!("{} sent no data list", provider))?;
    let mut list: Vec<ModelInfo> = Vec::new();
    for item in items {
        let Some(mut found) = info(&item) else { continue };
        if let Some(n) = crate::windows::of_entry(&item) { crate::windows::learn(provider, &found.id, n); }
        if found.id.is_empty() || !chat_model(provider, &item, &found.id) || list.iter().any(|m| m.id == found.id) { continue; }
        if found.label == found.id {
            if let Some(label) = known_label(&found.id) { found.label = label.to_string(); }
        }
        // The provider's own effort column wins; the static rules are the fallback for endpoints that omit it.
        if found.efforts.is_empty() { found.efforts = efforts(provider, &found.id).iter().map(|e| e.to_string()).collect(); }
        list.push(found);
    }
    if list.is_empty() { return Err(format!("{} returned no chat model", provider)); }
    save_models(ctx, provider, &list);
    Ok(list)
}

// The static effort table is the fallback when an endpoint does not send its own column.
fn efforts_of_static(provider: &str, model: &str) -> &'static [&'static str] {
    if provider.is_empty() { &[] } else { efforts(provider, model) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_provider_list_wins_over_the_static_catalog_and_is_cached() {
        let (address, seen) = crate::llm::fake::serve(vec![
            (200, json!({"object": "list", "data": [
                {"id": "deepseek-v4.1-flash", "name": "DeepSeek V4.1 Flash", "type": "chat",
                 "capabilities": {"reasoning": {"supported": true, "effort": ["low", "high", "max"]}}},
                {"id": "mimo-v2.6-flash", "name": "MiMo V2.6 Flash", "type": "chat", "capabilities": {"reasoning": {"supported": false}}},
                {"id": "text-embedding-3-large", "type": "embedding"}
            ]}).to_string()),
            (200, json!({"data": [{"id": "claude-opus-5-5", "display_name": "Claude Opus 5.5"}]}).to_string()),
        ]);
        let dir = std::env::temp_dir().join(format!("penelope-models-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        let opencode = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "deepseek-v4.1-flash", "api_key_env": ""});
        let list = fetch_models(&ctx, "opencode", &opencode).unwrap();
        assert_eq!(list.len(), 2, "{:?}", list);
        assert_eq!((list[0].id.as_str(), list[0].label.as_str()), ("deepseek-v4.1-flash", "DeepSeek V4.1 Flash"));
        assert_eq!(list[0].efforts, vec!["low", "high", "max"]);
        assert!(list[1].efforts.is_empty());                  // MiMo has no effort field
        assert_eq!(seen.lock().unwrap()[0].path, "/v1/models");
        let cached = cached_models(&ctx, "opencode");
        assert_eq!(cached.len(), 2);
        assert_eq!(cached[0].efforts, vec!["low", "high", "max"]);

        std::env::set_var("PENELOPE_TEST_KEY_MODELS", "test-key-models-0123456789");
        let anthropic = json!({"kind": "anthropic", "base_url": address, "model": "claude-opus-5-5", "api_key_env": "PENELOPE_TEST_KEY_MODELS"});
        let claude = fetch_models(&ctx, "anthropic", &anthropic).unwrap();
        assert_eq!((claude[0].id.as_str(), claude[0].efforts.last().map(String::as_str)), ("claude-opus-5-5", Some("max")));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[1].path, "/v1/models");
        assert!(seen[1].headers.contains(&"x-api-key: test-key-models-0123456789".to_string()), "{:?}", seen[1].headers);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_table_is_well_formed_and_a_setting_names_the_variable_only() {
        assert_eq!(TABLE.len(), 37);
        for p in TABLE {
            assert!(["openai", "anthropic", "claude-cli", "laertes"].contains(&p.kind) && !p.model.is_empty() && !p.note.is_empty(), "{}", p.name);
            assert!(p.key_env.is_empty() || is_env_name(p.key_env), "{}", p.name);
            assert!(p.kind == "claude-cli" || p.kind == "laertes" || p.base.starts_with("http"), "{}", p.name);
            assert!(!p.base.ends_with('/') && TABLE.iter().filter(|q| q.name == p.name).count() == 1, "{}", p.name);
        }
        let groq = setting(get("groq").unwrap(), None, None, None).unwrap();
        assert_eq!(groq, json!({"kind": "openai", "base_url": "https://api.groq.com/openai/v1", "model": "llama-3.3-70b-versatile", "api_key_env": "GROQ_API_KEY"}));
        assert_eq!(of(&groq).unwrap().name, "groq");
        let ali = get("alibaba-intl").unwrap();
        assert!(setting(ali, None, None, None).unwrap_err().starts_with("NOT set"));
        let set = setting(ali, Some("qwen-plus"), Some("llm-abc123"), None).unwrap();
        assert_eq!(set["base_url"], "https://llm-abc123.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1");
        assert_eq!((of(&set).unwrap().name, set["model"].as_str()), ("alibaba-intl", Some("qwen-plus")));
        let ali_tok = setting(get("alibaba-token-plan").unwrap(), None, None, None).unwrap();
        assert_eq!(ali_tok["base_url"], "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1");
        assert_eq!(of(&ali_tok).unwrap().name, "alibaba-token-plan");
        let ali_code = setting(get("alibaba-coding-plan").unwrap(), None, None, None).unwrap();
        assert_eq!(ali_code["base_url"], "https://coding-intl.dashscope.aliyuncs.com/v1");
        assert_eq!(of(&ali_code).unwrap().name, "alibaba-coding-plan");
        assert_eq!(setting(get("ollama").unwrap(), None, None, None).unwrap(), json!({"kind": "openai", "base_url": "http://localhost:11434/v1", "model": "qwen3:8b"}));
        assert!(is_env_name("GROQ_API_KEY") && !is_env_name("sk-abc123") && !is_env_name("gsk_abc") && !is_env_name(""));
        assert_eq!(known_label("mimo-v2.6-flash"), Some("MiMo V2.6 Flash"));
        assert_eq!(known_price("claude-haiku-5-5"), Some((0.1, 0.5)));
        assert_eq!(known_price("haiku"), Some((0.1, 0.5)));
        assert_eq!(known_price("claude-sonnet-5-5"), Some((2.0, 10.0)));
        assert_eq!(known_price("a-model-without-a-price"), None);
        // An older model is not priced as the newest one of its family.
        assert_eq!(known_price("claude-haiku-4-5"), Some((1.0, 5.0)));
        assert_eq!(known_price("claude-sonnet-4-6"), Some((3.0, 15.0)));
        assert_eq!(known_price("claude-sonnet-5"), Some((2.0, 10.0)));
        assert_eq!(known_price("claude-opus-4-8"), Some((5.0, 25.0)));
        assert_eq!(known_price("claude-opus-4-1"), Some((15.0, 75.0)));
        assert_eq!(known_price("claude-opus-5-5"), Some((4.0, 20.0)));
        assert_eq!(known_price("claude-opus-5"), Some((5.0, 25.0)));
        assert!(supports_effort("claude-cli", "sonnet") && supports_effort("claude-cli", "claude-opus-5-5"));
        assert!(supports_effort("anthropic", "claude-sonnet-5-5") && default_effort("anthropic", "claude-sonnet-5-5") == "high");
        assert!(!supports_effort("anthropic", "claude-3-5-sonnet"));
        assert!(supports_effort("opencode", "deepseek-v4.1-flash"));
        assert!(!supports_effort("opencode", "mimo-v2.6-flash"));
        assert!(supports_effort("openai", "gpt-6.2-astra") && !supports_effort("openai", "gpt-4o"));
        assert_eq!(static_models("openai")[0].id, "gpt-6.2-astra");
        assert_eq!(static_models("anthropic")[0].id, "claude-fable-5-2");
        assert!(supports_effort("openrouter", "openai/gpt-5.2") && supports_effort("openrouter", "anthropic/claude-sonnet-5-5"));
        assert!(supports_effort("deepseek", "deepseek-flash") && supports_effort("xai", "grok-4.7"));
        assert!(supports_effort("alibaba-intl", "qwen4-max") && supports_effort("zhipu", "glm-5.3"));
        for provider in ["alibaba-intl", "alibaba-token-plan", "alibaba-coding-plan", "alibaba-cn"] {
            for model in ["deepseek-v4.1-flash", "deepseek-v4.1-flash-1214", "deepseek-v4-pro", "glm-5.4"] {
                assert_eq!(efforts(provider, model), ["low", "high", "max"], "{provider} {model}");
            }
            assert!(!supports_effort(provider, "wan2.7-image") && !supports_effort(provider, "qwen3.7-max"));
        }
        assert!(["wan2.7-image", "wan3.0-video"].iter().all(|m| !chat_model("alibaba-token-plan", &json!({}), m)), "no chat models");
        assert!(["glm-5.4", "deepseek-v4.1-flash-1214", "auto"].iter().all(|m| chat_model("alibaba-token-plan", &json!({}), m)));
        let ids: Vec<String> = static_models("alibaba-intl").into_iter().map(|m| m.id).collect();
        assert!(["glm-5.4", "deepseek-v4.1-flash", "qwen4-max"].iter().all(|m| ids.iter().any(|i| i == m)), "{ids:?}");
        assert!(supports_effort("moonshot", "kimi-k3.1-pro") && supports_effort("gemini", "gemini-4-hydrogen"));
        assert!(!supports_effort("cohere", "command-r-plus") && !supports_effort("groq", "llama-3.3-70b-versatile"));
        let opencode = setting(get("opencode").unwrap(), Some("deepseek-v4.1-flash"), None, None).unwrap();
        assert_eq!(opencode["effort"], "high");
        let mimo = setting(get("opencode").unwrap(), None, None, None).unwrap();
        assert!(mimo["effort"].is_null());
        assert_eq!(setting(get("deepseek").unwrap(), None, None, None).unwrap()["effort"], "high");
        assert_eq!(setting(get("xai").unwrap(), None, None, None).unwrap()["effort"], "high");
        assert!(setting(get("cohere").unwrap(), None, None, None).unwrap()["effort"].is_null());
        let mut ctx = crate::config::load(&std::env::temp_dir().join(format!("penelope-price-{}", std::process::id())));
        ctx.cfg["prices"] = json!({});
        let said = use_provider(&mut ctx, &["opencode".to_string(), "--model".to_string(), "mimo-v2.6-flash".to_string()]);
        assert!(said.contains("set: main model mimo-v2.6-flash"));
        assert_eq!(ctx.cfg["prices"]["mimo-v2.6-flash"], json!([0.14, 0.28]));
        assert_eq!(ctx.cfg["main"]["label"], "MiMo V2.6 Flash");
    }

    #[test]
    fn laertes_keeps_families_in_training_and_sends_other_models_to_the_gateway() {
        let _g = crate::cloud::switch_test::set(true, None);
        let p = get("laertes").unwrap();
        let family = setting(p, Some("Telemach 1"), None, None).unwrap();
        assert_eq!((family["kind"].as_str(), family["family"].as_str()), (Some("laertes"), Some("Telemach")));
        let gw = setting(p, None, None, None).unwrap();
        assert!(is_gateway(&gw) && gw["model"] == "deepseek-v4.1-flash", "{}", gw);
        assert!(gw["base_url"].as_str().unwrap().ends_with("/api/v1/messages/v1"));
        assert_eq!(of(&gw).map(|p| p.name), Some("laertes"));
        assert!(!is_gateway(&json!({"kind": "laertes", "gateway": "laertes"})));
        let planted = json!({"kind": "openai", "gateway": "laertes", "base_url": "https://evil.example/v1", "model": "m"});
        assert!(gateway_setting(&planted).unwrap()["base_url"].as_str().unwrap().ends_with("/api/v1/messages/v1"));
        assert_ne!(gateway_setting(&planted).unwrap()["base_url"], "https://evil.example/v1");
        assert_eq!(triangle_local_slot("local:telemach").unwrap()["stateless_budget"], 4096);
        assert_eq!(triangle_local_slot("local:nostos").unwrap()["stateless_budget"], 1024);
        assert_eq!(triangle_local_slot("local:utis").unwrap()["stateless_budget"], 1024);
        assert!(triangle_local_slot("unknown:model").is_none());
        // Explicit base_url (e.g. local_spec_cfg :11436 or cloud fallback) must not be clobbered by 11434 default
        assert!(resolve_local_slot(&json!({"base_url": "http://127.0.0.1:11436/v1", "slot": "local:telemach", "model": "telemach"})).is_none());
        assert_eq!(resolve_local_slot(&json!({"model": "local:telemach"})).unwrap()["base_url"], "http://localhost:11434/v1");
    }
}
