//! The two wire formats for models behind an HTTP address: `openai` (chat completions) and `anthropic` (the Messages
//! API). Both run the same tool loop: send the history, run the tool calls of the answer, send the results, until an
//! answer comes without a tool call. The history keeps the format of its kind, so it can go back unchanged.

use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// The version header of the Messages API, from the API reference on 2026-11-24. The setting `api_version` replaces it.
pub const ANTHROPIC_VERSION: &str = "2026-10-21";
/// Upper limit of one answer in tokens for the `anthropic` kind, where the field is required. The setting `max_tokens` replaces it.
pub const MAX_TOKENS: u64 = 16000;

pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
}

/// One answer of a model.
pub struct Reply {
    pub text: String,
    pub calls: Vec<ToolCall>,
    /// The message as the history keeps it: every block the provider sent, in its order.
    pub message: Value,
    pub tokens_in: u64,
    pub cache_read_in: u64,
    pub cache_write_in: u64,
    pub tokens_out: u64,
    /// The part of `tokens_in` the provider served from its prompt cache (0 when it reports none).
    pub cached: u64,
    /// `stop_reason` or `finish_reason` of the provider.
    pub stop: String,
    /// True when the provider sent no token count and the numbers are estimates (four characters a token).
    pub estimated: bool,
    /// The model that answered when it is not the one asked for: the successor after a 410 "deprecated". Usage and
    /// cost are booked under this name.
    pub served_model: Option<String>,
}

/// What a tool loop used.
#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub tokens_in: u64,
    pub cache_read_in: u64,
    pub cache_write_in: u64,
    pub tokens_out: u64,
    pub steps: u64,
    /// The largest input of one request in the loop: the context at its fullest.
    pub max_in: u64,
    /// True when some token count of the loop is an estimate, because a stream carried no usage or broke off.
    pub estimated: bool,
    /// The part of `tokens_in` served from the provider's prompt cache.
    pub cached: u64,
    /// OpenAI and Azure charge 0.5x for cached input reads. `billed_in` books the others with a tenth.
    pub cache_read_half: bool,
    /// The successor model that served a request after a 410 (see `Reply::served_model`).
    pub served_model: Option<String>,
    /// Per-step token counts of the most recently completed round (for live `Event::Usage` reporting).
    pub last_in: u64,
    pub last_cached: u64,
    pub last_out: u64,
}

impl Usage {
    /// Counts one answer of the provider.
    pub fn add(&mut self, reply: &Reply) {
        self.estimated |= reply.estimated;
        if reply.served_model.is_some() { self.served_model = reply.served_model.clone(); }
        self.last_in = reply.tokens_in;
        self.last_cached = reply.cached;
        self.last_out = reply.tokens_out;
        self.tokens_in += reply.tokens_in;
        self.cache_read_in += reply.cache_read_in;
        self.cache_write_in += reply.cache_write_in;
        self.max_in = self.max_in.max(reply.tokens_in);
        self.cached += reply.cached;
        self.tokens_out += reply.tokens_out;
    }

    /// Adds the usage of another call to the same model.
    pub fn add_usage(&mut self, other: &Usage) {
        self.estimated |= other.estimated;
        if other.served_model.is_some() { self.served_model = other.served_model.clone(); }
        (self.last_in, self.last_cached, self.last_out) = (other.last_in, other.last_cached, other.last_out);
        self.tokens_in += other.tokens_in;
        self.cache_read_in += other.cache_read_in;
        self.cache_write_in += other.cache_write_in;
        self.max_in = self.max_in.max(other.max_in);
        self.cached += other.cached;
        self.tokens_out += other.tokens_out;
        self.cache_read_half |= other.cache_read_half;
    }

    /// The model name to book the usage under: the successor of a deprecated model when one answered, else `asked`.
    pub fn model_name(&self, asked: &str) -> String {
        self.served_model.clone().unwrap_or_else(|| asked.to_string())
    }

    /// The input tokens of a row in `usage.json`: cache reads at 0.1x (0.5x for OpenAI/Azure), writes at 1.25x. The euro
    /// comes from `cost::euro_of`, which knows the cache price of the model.
    pub fn billed_in(&self) -> u64 {
        if self.cache_read_in == 0 && self.cache_write_in == 0 {
            return self.tokens_in;
        }
        let uncached = self.tokens_in.saturating_sub(self.cache_read_in + self.cache_write_in);
        let cache_read_cost = if self.cache_read_half {
            self.cache_read_in / 2
        } else {
            self.cache_read_in / 10
        };
        uncached + (self.cache_write_in.saturating_mul(5) / 4) + cache_read_cost
    }
}

pub(crate) fn model_uses_half_cache_rate(model: &Value) -> bool {
    let kind = kind_of(model);
    if kind == "anthropic" {
        return false;
    }
    let base = model["base_url"]
        .as_str()
        .or_else(|| model["base"].as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let name = model["model"].as_str().unwrap_or("").to_ascii_lowercase();
    if base.contains("deepseek") || name.contains("deepseek") || name.contains("claude") {
        return false;
    }
    base.contains("api.openai.com")
        || base.contains("azure")
        || name.starts_with("gpt-")
        || name.starts_with("o1")
        || name.starts_with("o3")
        || name.starts_with("o4")
        || name.starts_with("codex-")
}

/// Clones `history` and attaches an Anthropic ephemeral cache breakpoint on the last user/tool_result message
/// once the conversation has at least 2 messages (multi-round tool loops and multi-turn chats).
fn with_history_cache(history: &[Value]) -> Vec<Value> {
    let mut msgs = history.to_vec();
    if msgs.len() < 2 {
        return msgs;
    }
    if let Some(last_user) = msgs.iter_mut().rev().find(|m| m["role"] == "user") {
        match &mut last_user["content"] {
            Value::String(s) if !s.is_empty() => {
                let text = s.clone();
                last_user["content"] = json!([{"type": "text", "text": text, "cache_control": {"type": "ephemeral"}}]);
            }
            Value::Array(blocks) => {
                if let Some(last_block) = blocks.last_mut() {
                    if last_block.is_object() {
                        last_block["cache_control"] = json!({"type": "ephemeral"});
                    }
                }
            }
            _ => {}
        }
    }
    msgs
}

pub fn is_api(kind: &str) -> bool {
    kind == "openai" || kind == "anthropic"
}

pub fn kind_of(model: &Value) -> &str {
    model["kind"].as_str().unwrap_or("claude-cli")
}

pub fn user_message(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

pub(crate) fn assistant_message(wire_kind: &str, text: &str) -> Value {
    if wire_kind == "anthropic" {
        json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
    } else {
        json!({"role": "assistant", "content": text})
    }
}

/// Appends a user message or merges a text block into the trailing user message when using Anthropic wire format,
/// preventing illegal two-consecutive-user-message turns after `tool_result` blocks.
pub(crate) fn append_user_or_merge(history: &mut Vec<Value>, wire_kind: &str, text: &str) {
    if wire_kind == "anthropic" {
        if let Some(last) = history.last_mut() {
            if last["role"] == "user" {
                match &mut last["content"] {
                    Value::Array(blocks) => {
                        blocks.push(json!({"type": "text", "text": text}));
                        return;
                    }
                    Value::String(s) => {
                        s.push_str("\n\n");
                        s.push_str(text);
                        return;
                    }
                    _ => {}
                }
            }
        }
    }
    history.push(user_message(text));
}

/// The messages that carry tool results back, in the format of the kind. The Messages API takes all results of one
/// answer in a single user message. Chat completions take one message with the role `tool` per call.
pub fn result_messages(kind: &str, results: &[(String, String, bool)]) -> Vec<Value> {
    if kind == "text" {
        // Text tool calls (`"tool_format": "text"`): the results go back as one user message of <tool_response> blocks.
        let body: Vec<String> = results.iter().map(|(id, text, ok)| format!("<tool_response id=\"{}\"{}>\n{}\n</tool_response>", id,
                                                                            if *ok { "" } else { " error=\"true\"" }, text)).collect();
        return vec![user_message(&body.join("\n"))];
    }
    if kind == "anthropic" {
        let blocks: Vec<Value> = results.iter().map(|(id, text, ok)| {
            let mut b = json!({"type": "tool_result", "tool_use_id": id, "content": text});
            if !ok {
                b["is_error"] = json!(true);
            }
            b
        }).collect();
        return vec![json!({"role": "user", "content": blocks})];
    }
    results.iter().map(|(id, text, _)| json!({"role": "tool", "tool_call_id": id, "content": text})).collect()
}

/// A text from a provider with the key taken out. A provider can repeat a key in an error message.
pub(crate) fn scrub(text: &str, key: &str) -> String {
    let text = if key.len() < 6 { text.to_string() } else { text.replace(key, "[key]") };
    // The own provider key of the person travels to the Messages API only; no error text carries it back.
    match crate::cloud::provider_key() {
        Some(own) if own.len() >= 6 => text.replace(&own, "[key]"),
        _ => text,
    }
}

/// One raw HTTP answer. The body stays text until the key is scrubbed out of it.
struct RawReply {
    status: u16,
    location: Option<String>,
    retry_after: Option<u64>,
    /// `x-laertes-quota-reason` of an answer from the Messages API, else `None`.
    reason: Option<String>,
    body: String,
}

fn send_raw(url: &str, headers: &[(String, String)], body: &Value, seconds: u64) -> Result<RawReply, String> {
    let mut req = crate::net::agent(seconds).post(url);
    for (name, value) in headers {
        req = req.set(name, value);
    }
    let read = |resp: ureq::Response| -> Result<RawReply, String> {
        let status = resp.status();
        let location = resp.header("location").map(str::to_string);
        let retry_after = resp.header("retry-after").and_then(|s| s.parse::<u64>().ok());
        let reason = crate::cloud::observe(url, &|n| resp.header(n).map(str::to_string));
        let body = resp.into_string().map_err(|e| format!("the answer of {} could not be read: {}", url, e))?;
        Ok(RawReply { status, location, retry_after, reason, body })
    };
    match req.send_json(body.clone()) {
        Ok(resp) => read(resp),
        Err(ureq::Error::Status(_, resp)) => read(resp),
        Err(e) => Err(format!("no answer from {}: {}", url, e)),
    }
}

/// Sends one request in a thread and returns as soon as the cancel flag is set. The socket of the abandoned request
/// closes at its own timeout; the part itself is over at once, which is what a kill promises.
fn send_cancel(url: &str, headers: &[(String, String)], body: &Value, seconds: u64, cancel: &AtomicBool) -> Result<RawReply, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err("stopped".to_string());
    }
    let (tx, rx) = mpsc::channel();
    let label = url.to_string();
    let (url, headers, body) = (url.to_string(), headers.to_vec(), body.clone());
    std::thread::spawn(move || { let _ = tx.send(send_raw(&url, &headers, &body, seconds)); });
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("stopped".to_string());
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(format!("no answer from {}", label)),
        }
    }
}

/// Sleeps in short pieces so a kill does not wait for the retry pause. False means cancelled.
pub(crate) fn sleep_cancel(seconds: u64, cancel: Option<&AtomicBool>) -> bool {
    let until = std::time::Instant::now() + Duration::from_secs(seconds);
    while std::time::Instant::now() < until {
        if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    cancel.map(|c| !c.load(Ordering::SeqCst)).unwrap_or(true)
}

pub(crate) fn is_transient_transport(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("timed out")
        || m.contains("timeout")
        || m.contains("eof")
        || m.contains("reset")
        || m.contains("broken pipe")
        || m.contains("aborted")
        || m.contains("temporar")
        || m.contains("stalled")
}

/// Sends one request and returns the body as JSON. Status 429, 5xx and transient transport drops are tried again twice.
/// A set cancel flag ends the wait at once, including the pause between two tries.
fn post(url: &str, headers: &[(&str, String)], body: &Value, key: &str, seconds: u64, cancel: Option<&AtomicBool>) -> Result<Value, String> {
    let headers: Vec<(String, String)> = headers.iter().map(|(name, value)| (name.to_string(), value.clone())).collect();
    let mut wait = 2;
    for attempt in 0..3 {
        if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
            return Err("stopped".to_string());
        }
        let res = match cancel {
            Some(cancel) => send_cancel(url, &headers, body, seconds, cancel),
            None => send_raw(url, &headers, body, seconds),
        };
        let raw = match res {
            Ok(r) => r,
            Err(e) => {
                let cleaned = scrub(&e, key);
                if attempt < 2 && cleaned != "stopped" && is_transient_transport(&cleaned) {
                    if attempt > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    continue;
                }
                return Err(cleaned);
            }
        };
        if (300..400).contains(&raw.status) {
            let to = raw.location.as_deref().unwrap_or("an address the answer did not name");
            return Err(format!("{} answered with a redirect to {}. Redirects are not followed, so the key cannot travel to another host.", url, to));
        }
        let text = scrub(&raw.body, key);
        if (200..300).contains(&raw.status) {
            return serde_json::from_str(&text).map_err(|_| format!("{} answered with text that is no JSON", url));
        }
        let code = raw.status;
        // A refusal by quota, spending limit or company policy stays the same on every try: the message of the server is
        // the error, nothing is sent again.
        if let Some(said) = crate::cloud::hard_refusal(url, code, raw.reason.as_deref(), &text) {
            return Err(said);
        }
        if (code == 429 || code >= 500) && attempt < 2 && !quota_used_up(code, &text) {
            let pause = raw.retry_after.unwrap_or(wait).min(20);
            if !sleep_cancel(pause, cancel) {
                return Err("stopped".to_string());
            }
            wait *= 3;
            continue;
        }
        return Err(status_error(url, code, &text));
    }
    Err(format!("{} gave no answer in 3 tries", url))
}

pub use crate::llmstream::Piece;

/// Endpoints that refused a streamed request in this process, by address and model. They get the plain request at once.
static NO_STREAM: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// One request. With a piece callback it streams and returns the answer in the shape of a plain answer; a refusal of
/// the streamed request falls back to the plain one.
#[allow(clippy::too_many_arguments)]
fn send(model: &Value, url: &str, headers: &[(&str, String)], mut body: Value, key: &str, seconds: u64, cancel: Option<&AtomicBool>,
        anthropic: bool, on_piece: Option<&mut dyn FnMut(Piece)>) -> Result<Value, String> {
    // The last check before the request leaves: the privacy policy over every message, whatever put it there.
    crate::policy::net(&mut body)?;
    let name = format!("{}|{}", url, body["model"].as_str().unwrap_or(""));
    let wanted = model["stream"].as_bool().unwrap_or(true) && !NO_STREAM.lock().map(|l| l.contains(&name)).unwrap_or(false);
    let Some(on_piece) = on_piece.filter(|_| wanted) else {
        return post(url, headers, &body, key, seconds, cancel);
    };
    let plain = body.clone();
    body["stream"] = json!(true);
    if !anthropic {
        body["stream_options"] = json!({"include_usage": true});          // without it an OpenAI-style stream carries no token count
    }
    let owned: Vec<(String, String)> = headers.iter().map(|(n, v)| (n.to_string(), v.clone())).collect();
    let idle_override = model["stream_idle_timeout"].as_u64();
    match crate::llmstream::run_idle(url, &owned, &body, key, seconds, idle_override, cancel, anthropic, on_piece)? {
        crate::llmstream::Outcome::Answer(v) => Ok(v),
        crate::llmstream::Outcome::Refused(said) => {
            // A client error can mean the endpoint cannot stream or that the request is wrong. The plain request
            // tells: when it works, streaming is what the endpoint refuses; when it fails too, its error is the real
            // one. The endpoint is marked only for a refusal that names the stream or a plain request that works.
            let named = said.to_lowercase().contains("stream");
            let mark = |name: String| if let Ok(mut list) = NO_STREAM.lock() { list.push(name) };
            match post(url, headers, &plain, key, seconds, cancel) {
                Ok(v) => { mark(name); Ok(v) }
                Err(e) => { if named { mark(name); } Err(e) }
            }
        }
    }
}

/// The error text for an answer with a status outside 2xx. `text` is the body with the key already scrubbed out.
/// True for the answer of the Laertes gateway when the plan quota is used up. Waiting does not help until the next
/// month, so the request is not tried again.
pub(crate) fn quota_used_up(code: u16, text: &str) -> bool {
    code == 429 && text.contains("\"quota_exceeded\"")
}

/// The successor a deprecated model names. `error` is a `status_error` text: `status 410: Model A has been deprecated. Use
/// B instead.` gives `B`. Any other status, a text without `Use <model> instead` and a successor equal to the model give
/// None, so the caller retries once and never loops.
pub(crate) fn replacement_model(error: &str, current: &str) -> Option<String> {
    if !error.contains("status 410") {
        return None;
    }
    let after = error.split("Use ").nth(1)?;
    let (name, _) = after.split_once(" instead")?;
    let name = name.trim().trim_matches(|c| matches!(c, '`' | '\'' | '"'));
    let valid = !name.is_empty() && name.len() <= 100 && !name.contains(char::is_whitespace)
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '/'));
    if valid && name != current { Some(name.to_string()) } else { None }
}

/// The provider table entry of a setting. In tests a runtime key `_provider` names it, because a fake server is no table address.
fn provider_name(model: &Value) -> Option<&'static str> {
    #[cfg(test)]
    if let Some(n) = model["_provider"].as_str() {
        return crate::providers::get(n).map(|p| p.name);
    }
    crate::providers::of(model).map(|p| p.name)
}

/// True when `new` is a model of the provider of `model`: in the provider's table or in a cached model list.
fn swap_allowed(model: &Value, new: &str) -> bool {
    match provider_name(model) {
        Some(p) => crate::providers::model_known(p, new, &crate::cursor::roots()),
        None => false,
    }
}

pub(crate) fn status_error(url: &str, code: u16, text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let said = v["error"]["message"].as_str().or(v["message"].as_str()).or(v["error"].as_str()).map(String::from)
        .unwrap_or_else(|| text.split_whitespace().collect::<Vec<_>>().join(" "));
    let hint = match code {
        401 | 403 => ". Check the API key: run 'penelope login <provider>' (or /providers in TUI; 'penelope providers' shows key status)",
        404 => ". Check the address and the model name in config.json",
        _ => "",
    };
    let text = format!("{} answered with status {}: {}{}", url, code, said.chars().take(300).collect::<String>(), hint);
    crate::workers::heard(&text);
    text
}

/// One request to the model of a setting. `history` holds messages in the format of the setting's kind. `tools` are
/// tool descriptions in the MCP form with `name`, `description` and `inputSchema`.
/// The effort level of a setting, when the provider accepts one.
/// True for a model behind the OpenCode gateway (opencode.ai), which routes by the `x-opencode-session` header.
pub fn needs_opencode_session(model: &Value) -> bool {
    model["base_url"].as_str().map(|u| u.contains("://opencode.ai/") || u.contains(".opencode.ai/")).unwrap_or(false)
}

pub fn effort(model: &Value) -> Option<&str> {
    let name = model["model"].as_str().unwrap_or("");
    let provider = match kind_of(model) {
        "claude-cli" => "claude-cli",
        "anthropic" => "anthropic",
        kind => crate::providers::of(model).map(|p| p.name).unwrap_or(match kind { "openai" => "openai", _ => "" }),
    };
    // A model without an effort field gets none, even when an old setting still names a level.
    if !crate::providers::supports_effort(provider, name) {
        return None;
    }
    model["effort"].as_str().filter(|e| !e.trim().is_empty()).or_else(|| Some(crate::providers::default_effort(provider, name)))
}

pub fn chat(model: &Value, system: &str, history: &[Value], tools: &[Value]) -> Result<Reply, String> {
    chat_cancel(model, system, history, tools, None)
}

/// `chat` with a cancel flag. The flag ends an HTTP request that is still waiting for its answer.
pub fn chat_cancel(model: &Value, system: &str, history: &[Value], tools: &[Value], cancel: Option<&AtomicBool>) -> Result<Reply, String> {
    chat_stream(model, system, history, tools, cancel, None)
}

/// `chat_cancel` with a callback for the pieces of the answer as they arrive (`stream: true`, server-sent events).
/// The answer is the same `Reply` either way. Without a callback, or when the setting says `"stream": false`, or when
/// the endpoint does not take a streamed request, the call is the plain one.
pub fn chat_stream(model: &Value, system: &str, history: &[Value], tools: &[Value], cancel: Option<&AtomicBool>,
                   on_piece: Option<&mut dyn FnMut(Piece)>) -> Result<Reply, String> {
    let out = chat_stream_inner(model, system, history, tools, cancel, on_piece);
    if let Err(e) = &out {
        // A missing key is a setup state, not a fault of the provider. A stop is the person's choice.
        if !e.starts_with("missing API key") && !cancel.map(|c| c.load(std::sync::atomic::Ordering::SeqCst)).unwrap_or(false) {
            crate::reports::provider_error(model, e);
        }
    }
    out
}

/// `prompt_cache_key` sends requests with one prefix to the same cache machines of OpenAI. The key follows the session
/// and the stable part of the prefix, so the agents of a cluster do not share one key. Other endpoints may refuse the
/// field and get none; `"body": {"prompt_cache_key": ...}` in the model setting replaces it.
fn cache_key(model: &Value, system: &str, tools: &[Value]) -> Option<String> {
    if !model["base_url"].as_str()?.starts_with("https://api.openai.com/") {
        return None;
    }
    let stable = system.split_once(DYNAMIC_SPLIT).map(|(stable, _)| stable).unwrap_or(system);
    let prefix = format!("{}\u{1f}{}\u{1f}{}", crate::ask::origin(), stable, Value::from(tools.to_vec()));
    Some(format!("penelope-{}", &crate::brief::sha256_hex(prefix.as_bytes())[..16]))
}

fn chat_stream_inner(model: &Value, system: &str, history: &[Value], tools: &[Value], cancel: Option<&AtomicBool>,
                     on_piece: Option<&mut dyn FnMut(Piece)>) -> Result<Reply, String> {
    let resolved;
    let model = if let Some(slot) = crate::providers::resolve_local_slot(model) {
        resolved = slot;
        &resolved
    } else if crate::providers::is_gateway(model) {
        resolved = crate::providers::gateway_setting(model)?;
        &resolved
    } else {
        model
    };
    let key = crate::providers::key(model);
    let base_check = model["base_url"].as_str().unwrap_or("");
    let local = ["http://localhost", "http://127.0.0.1", "http://[::1]"].iter().any(|h| base_check.starts_with(h));
    if key.is_empty() && !local {
        let table = crate::providers::of(model);
        let env = model["api_key_env"].as_str().unwrap_or("");
        let optional = table.map(|p| p.key_optional).unwrap_or(env.is_empty());
        if !optional {
            if let Some(p) = table {
                let env_note = if env.is_empty() { String::new() } else { format!(" ({})", env) };
                return Err(format!("missing API key for {}{}. Run: penelope login {} (or /providers in TUI)", p.name, env_note, p.name));
            } else {
                return Err(format!("missing API key in environment variable {}. Set {} before running.", env, env));
            }
        }
    }
    let name = model["model"].as_str().unwrap_or("");
    let seconds = model["timeout"].as_u64().unwrap_or(300);
    if kind_of(model) == "anthropic" {
        let base = model["base_url"].as_str().unwrap_or("https://api.anthropic.com").trim_end_matches('/');
        let limit = model["max_tokens"].as_u64().unwrap_or(MAX_TOKENS);
        let mut body = json!({"model": name, "max_tokens": limit, "messages": with_history_cache(history)});
        if !system.is_empty() {
            let blocks = match system.split_once(DYNAMIC_SPLIT) {
                Some((stable, dynamic)) if !dynamic.trim().is_empty() => json!([
                    {"type": "text", "text": stable, "cache_control": {"type": "ephemeral"}},
                    {"type": "text", "text": dynamic}
                ]),
                Some((stable, _)) => json!([
                    {"type": "text", "text": stable, "cache_control": {"type": "ephemeral"}}
                ]),
                None => json!([
                    {"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}
                ]),
            };
            body["system"] = blocks;
        }
        if let Some(level) = effort(model) {
            // Claude 5 turns thinking on with adaptive thinking and takes its depth from output_config.effort.
            // The older budget_tokens form is no longer accepted by the Claude 5 models.
            body["thinking"] = json!({"type": "adaptive"});
            body["output_config"] = json!({"effort": level});
        }
        if !model["stop"].is_null() {
            body["stop_sequences"] = model["stop"].clone();
        }
        if !tools.is_empty() {
            let mut api_tools: Vec<Value> = tools.iter()
                .map(|t| json!({"name": t["name"], "description": t["description"], "input_schema": t["inputSchema"]}))
                .collect();
            if let Some(last) = api_tools.last_mut() {
                last["cache_control"] = json!({"type": "ephemeral"});
            }
            body["tools"] = Value::Array(api_tools);
        }
        let mut headers = vec![("anthropic-version", model["api_version"].as_str().unwrap_or(ANTHROPIC_VERSION).to_string())];
        if let Some(extra) = model["headers"].as_object() {
            for (name, value) in extra {
                if let Some(v) = value.as_str() { headers.push((name.as_str(), v.to_string())); }
            }
        }
        if !key.is_empty() {
            headers.push(("x-api-key", key.clone()));
        }
        if !model["fallbacks"].is_null() {          // a second model takes over inside the same request when the first declines
            body["fallbacks"] = model["fallbacks"].clone();
            headers.push(("anthropic-beta", "server-side-fallback-2026-07-01".to_string()));
        }
        let v = send(model, &format!("{}/v1/messages", base), &headers, body, &key, seconds, cancel, true, on_piece)?;
        let stop = v["stop_reason"].as_str().unwrap_or("").to_string();
        let blocks = v["content"].as_array().cloned().unwrap_or_default();
        if blocks.is_empty() && stop.is_empty() {
            return Err(format!("the answer holds no content: {}", v.to_string().chars().take(200).collect::<String>()));
        }
        let preserve_ws = model["_preserve_whitespace"].as_bool() == Some(true);
        let raw_text = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
        let text = if preserve_ws { raw_text.trim_end_matches('\r').to_string() } else { raw_text.trim().to_string() };
        let mut calls: Vec<ToolCall> = blocks.iter().filter(|b| b["type"] == "tool_use").map(|b| ToolCall {
            id: b["id"].as_str().unwrap_or("").to_string(), name: b["name"].as_str().unwrap_or("").to_string(), args: b["input"].clone() }).collect();
        // A streamed input that did not parse is Null for the loop (which tells the model), but the history must keep an object.
        let blocks: Vec<Value> = blocks.into_iter().map(|mut b| { if b["type"] == "tool_use" && b["input"].is_null() { b["input"] = json!({}); } b }).collect();
        let mut text = text;
        if calls.is_empty() && model["tool_format"].as_str() == Some("text") && (text.contains("<tool_call>") || text.contains(DSML)) {
            let (found, rest) = text_tool_calls(&text);
            calls = found;
            text = rest;
        }
        let u = &v["usage"];
        let raw_in = u["input_tokens"].as_u64().unwrap_or(0);
        let cache_write_in = u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        let cache_read_in = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
        let tokens_in = raw_in + cache_write_in + cache_read_in;
        let detail = v["stop_details"]["category"].as_str().map(|c| format!(" (category {})", c)).unwrap_or_default();
        return Ok(Reply { text, calls, message: json!({"role": "assistant", "content": blocks}), tokens_in, cache_read_in, cache_write_in,
                          tokens_out: u["output_tokens"].as_u64().unwrap_or(0), cached: cache_read_in,
                          stop: format!("{}{}", stop, if stop == "refusal" { detail } else { String::new() }), estimated: u["estimated"].as_bool().unwrap_or(false),
                          served_model: None });
    }
    let base = model["base_url"].as_str().unwrap_or("http://localhost:11434/v1").trim_end_matches('/');
    let mut messages = Vec::new();
    if !system.is_empty() {
        // Stable prefix comes first so OpenAI/DeepSeek/vLLM automatic prefix caching hits on the entire stable block.
        let plain = system.replace(DYNAMIC_SPLIT, "\n\n");
        messages.push(json!({"role": "system", "content": plain}));
    }
    messages.extend(history.iter().cloned());
    let mut body = json!({"model": name, "messages": messages});
    if !tools.is_empty() {
        body["tools"] = tools.iter().map(|t| json!({"type": "function", "function": {"name": t["name"], "description": t["description"], "parameters": t["inputSchema"]}})).collect();
    }
    for field in ["temperature", "max_tokens", "stop", "latent_plug_id"] {          // sent only when the setting names them, some models refuse a temperature
        if !model[field].is_null() {
            body[field] = model[field].clone();
        }
    }
    if let Some(level) = effort(model) {
        body["reasoning_effort"] = json!(level);
    }
    if let Some(key) = cache_key(model, system, tools) {
        body["prompt_cache_key"] = json!(key);
    }
    // Fields only one provider knows, such as `enable_thinking` of Alibaba. They never replace the request itself.
    for (field, value) in model["body"].as_object().into_iter().flatten() {
        if !matches!(field.as_str(), "model" | "messages" | "tools" | "stream") { body[field] = value.clone(); }
    }
    let mut headers = Vec::new();
    if let Some(extra) = model["headers"].as_object() {
        for (name, value) in extra {
            if let Some(v) = value.as_str() { headers.push((name.as_str(), v.to_string())); }
        }
    }
    // The OpenCode gateway refuses a request without a session header (status 400). Configs written before the
    // provider catalog added it have none, so the header is filled in here.
    if needs_opencode_session(model) && !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("x-opencode-session")) {
        headers.push(("x-opencode-session", "penelope".to_string()));
    }
    // The Messages API of Laertes counts a request once per Idempotency-Key. `send` and `post` reuse these headers on
    // every retry and on the plain request after a refused stream, so one logical request carries one key.
    if crate::providers::is_gateway(model) && !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("idempotency-key")) {
        headers.push(("Idempotency-Key", crate::cloud::idempotency_key()));
    }
    if crate::providers::is_gateway(model) {
        crate::cloud::note_model(name);
        if let Some(own) = crate::cloud::provider_key() {
            headers.retain(|(n, _)| !n.eq_ignore_ascii_case("x-laertes-provider-key") && !n.eq_ignore_ascii_case("x-laertes-billing"));
            headers.push(("X-Laertes-Provider-Key", own));
            headers.push(("X-Laertes-Billing", "own_key".to_string()));
        }
    }
    if !key.is_empty() {
        headers.push(("Authorization", format!("Bearer {}", key)));
    }
    let url = format!("{}/chat/completions", base);
    let (streams, mut on_piece) = (on_piece.is_some(), on_piece);
    let mut sink = |p: Piece| if let Some(cb) = on_piece.as_mut() { cb(p) };
    let first = send(model, &url, &headers, body.clone(), &key, seconds, cancel, false, if streams { Some(&mut sink) } else { None });
    let mut served_model = None::<String>;
    let v = match first {
        // A deprecated model answers 410 and names its successor: the same request goes out once more with that model,
        // but only to a successor that the provider's model table or its cached model list holds. A server cannot send
        // the request, with its key, to a model name of its own choosing. The retry carries a new Idempotency-Key.
        Err(e) => match replacement_model(&e, name).filter(|new| swap_allowed(model, new)) {
            Some(new) => {
                let line = format!("Model {} is deprecated, replaced by {}.", name, new);
                crate::loom::warn(&line);
                if streams { sink(Piece::Thinking(&format!("{}\n", line))); }
                body["model"] = json!(new);
                for (n, v) in headers.iter_mut() {
                    if n.eq_ignore_ascii_case("idempotency-key") { *v = crate::cloud::idempotency_key(); }
                }
                served_model = Some(new);
                send(model, &url, &headers, body, &key, seconds, cancel, false, if streams { Some(&mut sink) } else { None })?
            }
            None => return Err(e),
        },
        Ok(v) => v,
    };
    let choice = &v["choices"][0];
    if !choice["message"].is_object() {
        return Err(format!("the answer holds no message: {}", v.to_string().chars().take(200).collect::<String>()));
    }
    let message = choice["message"].clone();
    let mut calls: Vec<ToolCall> = message["tool_calls"].as_array().cloned().unwrap_or_default().iter().map(|c| ToolCall {
        id: c["id"].as_str().unwrap_or("").to_string(), name: c["function"]["name"].as_str().unwrap_or("").to_string(),
        // The arguments arrive as a JSON text. A text that does not parse becomes Null and the loop reports it to the model.
        args: match &c["function"]["arguments"] {
            Value::String(s) => parse_tool_args(s),
            Value::Object(o) => Value::Object(o.clone()),
            _ => json!({}),
        } }).collect();
    let preserve_ws = model["_preserve_whitespace"].as_bool() == Some(true);
    let raw_content = message["content"].as_str().unwrap_or("");
    let mut text = if preserve_ws {
        raw_content.trim_end_matches('\r').to_string()
    } else {
        raw_content.trim().to_string()
    };
    // A server without a tool-call parser hands Qwen's <tool_call> blocks back as text. They become calls here. The
    // DSML and GLM templates count only in the text tool format: in native mode an answer that quotes such markup
    // (from a README or a fetched page) stays text.
    let templates = model["tool_format"].as_str() == Some("text");
    if calls.is_empty() && (text.contains("<tool_call>") || (templates && text.contains(DSML))) {
        let (found, rest) = text_tool_calls_with(&text, templates);
        calls = found;
        text = rest;
    }
    let prompt_tokens = v["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
    let cached_tokens = v["usage"]["prompt_cache_hit_tokens"]
        .as_u64()
        .or_else(|| v["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64())
        .or_else(|| v["usage"]["cached_tokens"].as_u64())
        .unwrap_or(0);
    Ok(Reply { text, calls, message,
               tokens_in: prompt_tokens, cache_read_in: cached_tokens, cache_write_in: 0,
               tokens_out: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
               cached: cached_tokens,
               stop: choice["finish_reason"].as_str().unwrap_or("").to_string(), estimated: v["usage"]["estimated"].as_bool().unwrap_or(false),
               served_model })
}

fn repair_malformed_json_args(raw: &str) -> Option<Value> {
    let mut s = raw.trim().to_string();
    if s.starts_with("```") {
        let stripped = s.trim_start_matches("```json").trim_start_matches("```").trim();
        s = stripped.strip_suffix("```").unwrap_or(stripped).trim().to_string();
    }
    // Strip trailing commas before `}` or `]`.
    let mut no_trailing = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    for i in 0..chars.len() {
        if chars[i] == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && matches!(chars[j], '}' | ']') {
                continue;
            }
        }
        no_trailing.push(chars[i]);
    }
    if let Ok(v) = serde_json::from_str::<Value>(&no_trailing) {
        return Some(v);
    }
    // Close up to 2 unclosed `{`/`[` braces on mildly truncated small-model tool calls.
    let mut stack = Vec::new();
    let (mut in_str, mut esc) = (false, false);
    for ch in no_trailing.chars() {
        if in_str {
            if esc { esc = false; } else if ch == '\\' { esc = true; } else if ch == '"' { in_str = false; }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => stack.push('}'),
            '[' => stack.push(']'),
            '}' | ']' => {
                if stack.last() == Some(&ch) { stack.pop(); }
            }
            _ => {}
        }
    }
    if in_str || stack.is_empty() || stack.len() > 2 {
        return None;
    }
    let mut closed = no_trailing;
    while let Some(c) = stack.pop() {
        closed.push(c);
    }
    serde_json::from_str::<Value>(&closed).ok()
}

fn parse_tool_args(s: &str) -> Value {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return v;
    }
    // Recover first valid JSON value when streamed chunks arrive concatenated (e.g. `{"command":"ls"}{}`).
    if let Some(Ok(v)) = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>().next() {
        return v;
    }
    if let Some(repaired) = repair_malformed_json_args(trimmed) {
        return repaired;
    }
    Value::Null
}

/// Tool calls written as text in the Qwen and Hermes format: one JSON object with `name` and `arguments` between
/// `<tool_call>` and `</tool_call>`, any number per answer. A `<think>` block is dropped. Returns the calls and the text
/// that is left, for example the reason after `none:` when no tool fits. A block that does not parse stays in the text.
/// GLM's `<arg_key>` bodies and DeepSeek's DSML blocks count too.
pub fn text_tool_calls(content: &str) -> (Vec<ToolCall>, String) {
    text_tool_calls_with(content, true)
}

/// `text_tool_calls`; with `templates` false only the JSON block counts, the GLM and DSML templates stay text.
pub fn text_tool_calls_with(content: &str, templates: bool) -> (Vec<ToolCall>, String) {
    let mut rest = content.to_string();
    if let (Some(start), Some(end)) = (rest.find("<think>"), rest.find("</think>")) {
        if end > start {
            rest.replace_range(start..end + "</think>".len(), "");
        }
    }
    let mut calls = Vec::new();
    let mut left = String::new();
    let mut cursor = rest.as_str();
    while let Some(open) = cursor.find("<tool_call>") {
        left.push_str(&cursor[..open]);
        let after = &cursor[open + "<tool_call>".len()..];
        let Some(close) = after.find("</tool_call>") else {
            left.push_str(&cursor[open..]);
            cursor = "";
            break;
        };
        let body = after[..close].trim();
        match serde_json::from_str::<Value>(body) {
            Ok(v) if v["name"].as_str().map(|n| !n.is_empty()).unwrap_or(false) => {
                let args = match &v["arguments"] {
                    Value::Object(o) => Value::Object(o.clone()),
                    Value::String(s) => parse_tool_args(s),
                    Value::Null => json!({}),
                    _ => Value::Null,
                };
                calls.push(ToolCall { id: format!("text-call-{}", calls.len() + 1), name: v["name"].as_str().unwrap().to_string(), args });
            }
            _ => match glm_call(body).filter(|_| templates) {
                Some((name, args)) => calls.push(ToolCall { id: format!("text-call-{}", calls.len() + 1), name, args }),
                None => left.push_str(&cursor[open..open + "<tool_call>".len() + close + "</tool_call>".len()]),
            },
        }
        cursor = &after[close + "</tool_call>".len()..];
    }
    left.push_str(cursor);
    if templates && calls.is_empty() && left.contains(DSML) {
        let (found, rest) = dsml_tool_calls(&left);
        calls = found;
        left = rest;
    }
    let text = left.trim();
    let text = text.strip_prefix("none:").map(str::trim).unwrap_or(text);
    (calls, text.to_string())
}

/// One call in GLM's own template, the body between `<tool_call>` and `</tool_call>`: the tool name, then pairs of
/// `<arg_key>K</arg_key><arg_value>V</arg_value>`. GLM-5.3 mixes that template with JSON when the prompt shows JSON
/// blocks, so the reader also takes `<arg_key>K": V</arg_value>`, attributes `K="V"`, and `name {json}` or
/// `name({json})`: in 39 stored first answers it reads 37, the strict template 7 of 20. Every value stays text (a JSON
/// string is unescaped), so `{"a": 1}` written as file content stays that text; `calibrate::typed_call` turns a value
/// into a number, bool, array or object where the tool's schema asks for one. None when the body does not start with
/// a tool name or holds text that is no pair.
pub fn glm_call(body: &str) -> Option<(String, Value)> {
    static NAME_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let name_re = NAME_RE.get_or_init(|| regex::Regex::new(r"^\s*([A-Za-z_][A-Za-z0-9_.-]*)").unwrap());
    let m = name_re.captures(body)?;
    let name = m[1].to_string();
    let mut rest = body[m.get(0)?.end()..].trim();
    if let Some(inner) = rest.strip_prefix('(') {
        rest = inner.trim_end().strip_suffix(')').unwrap_or(inner).trim();
    }
    if rest.starts_with('{') {
        if let Some(Ok(Value::Object(o))) = serde_json::Deserializer::from_str(rest).into_iter::<Value>().next() {
            return Some((name, Value::Object(o)));
        }
    }
    static KEY_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let key = KEY_RE.get_or_init(|| regex::Regex::new(r#"(?:^|<arg_key>|</arg_value>|"\s+)\s*"?([A-Za-z_][A-Za-z0-9_-]*)"?\s*(?:</arg_key>\s*<arg_value>|"\s*:\s*|:\s*|=\s*)"#).unwrap());
    let keys: Vec<regex::Captures> = key.captures_iter(rest).collect();
    if keys.is_empty() {
        return rest.trim_matches(|c: char| c == '{' || c == '}' || c.is_whitespace()).is_empty().then(|| (name, json!({})));
    }
    if keys[0].get(0)?.start() > 0 && !rest[..keys[0].get(0)?.start()].trim().is_empty() {
        return None;
    }
    let mut args = serde_json::Map::new();
    for (i, k) in keys.iter().enumerate() {
        let start = k.get(0)?.end();
        let end = keys.get(i + 1).and_then(|n| n.get(0)).map(|n| n.start()).unwrap_or(rest.len());
        args.insert(k[1].to_string(), json!(loose_value(&rest[start..end.max(start)])));
    }
    Some((name, Value::Object(args)))
}

/// The text of one loosely written value: closing tags and a trailing `}` or `)` go, a JSON string is unescaped, a
/// JSON value keeps its text, other text loses its surrounding quotes.
fn loose_value(raw: &str) -> String {
    let v = raw.replace("</arg_value>", "").replace("</arg_key>", "");
    let v = v.trim();
    let mut stream = serde_json::Deserializer::from_str(v).into_iter::<Value>();
    if let Some(Ok(x)) = stream.next() {
        let end = stream.byte_offset();
        if v[end..].trim().trim_matches(|c| c == '}' || c == ')' || c == '"').trim().is_empty() {
            return match x {
                Value::String(s) => s,
                _ => v[..end].to_string(),
            };
        }
    }
    let v = v.strip_prefix('"').unwrap_or(v);
    v.strip_suffix('"').unwrap_or(v).to_string()
}

/// Marker separating the cacheable stable system prompt from per-turn dynamic context.
pub const DYNAMIC_SPLIT: &str = "\n\n<!-- penelope:dynamic -->\n\n";

/// Marker of DeepSeek's own text template for tool calls (fullwidth bars).
pub const DSML: &str = "\u{ff5c}DSML\u{ff5c}";

/// Tool calls in DeepSeek's DSML template, which DeepSeek V4 writes when no API tool field is set:
/// `<｜DSML｜ invoke name="run">` with one `<｜DSML｜ parameter name="command" string="true">VALUE</｜DSML｜ parameter>`
/// per argument, inside a `calls` or `function_calls` block. `string="true"` keeps the value as text; any other value is
/// read as JSON and stays text when it does not parse. DeepSeek often closes a tag short (`</｜DSML｜>`), repeats a
/// closing tag or leaves one out, so an invoke runs to the next invoke and a value to the next DSML tag. The text from
/// the first to the last DSML tag leaves the answer; everything else stays.
pub fn dsml_tool_calls(content: &str) -> (Vec<ToolCall>, String) {
    let bar = "\u{ff5c}";
    let open = format!("<{}DSML{}", bar, bar);
    let close = format!("</{}DSML{}", bar, bar);
    static INVOKE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static PARAM_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let invoke = INVOKE_RE.get_or_init(|| regex::Regex::new(&format!(r#"<{b}DSML{b}\s*invoke\s+name="([^"]+)"\s*>"#, b = bar)).unwrap());
    let param = PARAM_RE.get_or_init(|| regex::Regex::new(&format!(r#"<{b}DSML{b}\s*parameter\s+name="([^"]+)"(?:\s+string="(true|false)")?\s*>"#, b = bar)).unwrap());
    let starts: Vec<regex::Captures> = invoke.captures_iter(content).collect();
    let mut calls = Vec::new();
    for (i, m) in starts.iter().enumerate() {
        let from = m.get(0).map(|x| x.end()).unwrap_or(0);
        let to = starts.get(i + 1).and_then(|n| n.get(0)).map(|n| n.start()).unwrap_or(content.len());
        let body = &content[from..to];
        let mut args = serde_json::Map::new();
        for p in param.captures_iter(body) {
            let vstart = p.get(0).map(|x| x.end()).unwrap_or(0);
            let tail = &body[vstart..];
            // The value ends at the next DSML tag, open or close.
            let vend = [tail.find(&close), tail.find(&open)].into_iter().flatten().min().unwrap_or(tail.len());
            let raw = &tail[..vend];
            let value = if p.get(2).map(|s| s.as_str()) == Some("true") {
                json!(raw)
            } else {
                serde_json::from_str(raw.trim()).unwrap_or_else(|_| json!(raw))
            };
            args.insert(p[1].to_string(), value);
        }
        calls.push(ToolCall { id: format!("text-call-{}", calls.len() + 1), name: m[1].to_string(), args: Value::Object(args) });
    }
    if calls.is_empty() {
        return (Vec::new(), content.to_string());
    }
    let first = [content.find(&open), content.find(&close)].into_iter().flatten().min().unwrap_or(0);
    let last_tag = content.rfind(&open).max(content.rfind(&close)).unwrap_or(first);
    let last = content[last_tag..].find('>').map(|i| last_tag + i + 1).unwrap_or(content.len());
    let rest = format!("{}{}", &content[..first], &content[last..]);
    (calls, rest.trim().to_string())
}

/// The tool loop. `history` grows by every message of the turn. `exec` runs one tool call and returns its text and
/// whether it worked. `on_text` gets the text a model writes next to tool calls. Returns the final answer.
#[allow(clippy::too_many_arguments)]
pub fn run_loop(model: &Value, system: &str, history: &mut Vec<Value>, tools: &[Value], rounds: usize, cancel: Option<&AtomicBool>, usage: &mut Usage,
                exec: &mut dyn FnMut(&ToolCall) -> (String, bool), on_text: &mut dyn FnMut(&str)) -> Result<String, String> {
    run_loop_with(model, system, history, tools, rounds, cancel, usage, &mut |_| None, exec, on_text)
}

/// `run_loop` with a tick after every model answer. The tick sees the usage of the whole loop; a returned text ends
/// the loop with that error. Clusters use it to check a budget and the zombie watch while a part is still running.
#[allow(clippy::too_many_arguments)]
pub fn run_loop_with(model: &Value, system: &str, history: &mut Vec<Value>, tools: &[Value], rounds: usize, cancel: Option<&AtomicBool>, usage: &mut Usage,
                     tick: &mut dyn FnMut(&Usage) -> Option<String>,
                     exec: &mut dyn FnMut(&ToolCall) -> (String, bool), on_text: &mut dyn FnMut(&str)) -> Result<String, String> {
    run_loop_full(model, system, history, tools, rounds, cancel, usage, tick, &mut || None, exec, on_text)
}

/// `run_loop_with` plus `after_round`, called once after the tools of a round ran and their results joined the history.
/// A returned text ends the turn with that answer and no further model call (calibration variant `stop-green`).
#[allow(clippy::too_many_arguments)]
pub fn run_loop_full(model: &Value, system: &str, history: &mut Vec<Value>, tools: &[Value], rounds: usize, cancel: Option<&AtomicBool>, usage: &mut Usage,
                     tick: &mut dyn FnMut(&Usage) -> Option<String>, after_round: &mut dyn FnMut() -> Option<String>,
                     exec: &mut dyn FnMut(&ToolCall) -> (String, bool), on_text: &mut dyn FnMut(&str)) -> Result<String, String> {
    run_loop_stream(model, system, history, tools, rounds, cancel, usage, tick, after_round, exec, on_text, None)
}

/// `run_loop_full` with a callback for the pieces of every answer while it is written. The callback gets text and
/// thinking as they arrive; `on_text` still gets the finished text next to tool calls.
#[allow(clippy::too_many_arguments)]
pub fn run_loop_stream(model: &Value, system: &str, history: &mut Vec<Value>, tools: &[Value], rounds: usize, cancel: Option<&AtomicBool>, usage: &mut Usage,
                       tick: &mut dyn FnMut(&Usage) -> Option<String>, after_round: &mut dyn FnMut() -> Option<String>,
                       exec: &mut dyn FnMut(&ToolCall) -> (String, bool), on_text: &mut dyn FnMut(&str),
                       on_piece: Option<&mut dyn FnMut(Piece)>) -> Result<String, String> {
    run_loop_stream_steered(model, system, history, tools, rounds, cancel, usage, tick, after_round, exec, on_text, on_piece, &mut Vec::new, &mut |_| {})
}

fn append_steer_message(history: &mut Vec<Value>, wire_kind: &str, text: &str, plans: bool) {
    // Without the line the model does the new work and the list the person sees never shows it (seen on 26.12.).
    let plan = if plans { " If it asks for more work and a plan is open, add a step for it: plan set with a new id and a goal, along with your next call." } else { "" };
    let prompt = format!("{} — incorporate this and continue.{}]:\n{}", STEERED, plan, text);
    append_user_or_merge(history, wire_kind, &prompt);
}

const STEERED: &str = "[User message injected during the active run";

/// The words the person sent into a running turn, when `m` holds some.
pub(crate) fn steered_words(m: &Value) -> Vec<String> {
    let words = |t: &str| t.trim_start().strip_prefix(STEERED).and_then(|r| r.split_once("]:\n")).map(|(_, w)| w.to_string());
    match &m["content"] {
        _ if m["role"] != "user" => Vec::new(),
        Value::String(s) => words(s).into_iter().collect(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).filter_map(words).collect(),
        _ => Vec::new(),
    }
}

/// Steps in a row with a single read each before the model is told to bundle them, and again after as many more. In a
/// run of 25.12. 163 of 196 steps held one call, and 34 of them could have gone along with another read.
const LONE_LOOKS: usize = 3;

/// Rounds in a row with the same calls and nothing new in the results, after which the turn ends. Each of them sends the
/// whole conversation again, and a model that got the same answer this often does not leave the circle by itself.
const SAME_ROUNDS: usize = 6;
/// The same for a round that only looks whether another agent has answered: nothing new is an honest result there.
const WAIT_ROUNDS: usize = 24;
const WAITS: [&str; 5] = ["team_read", "board_read", "agent_replies", "cluster_status", "job_read"];

/// How often this round may repeat. A refused call waits for nothing (`said` is None).
fn circle_limit(calls: &[ToolCall], said: Option<u64>) -> usize {
    if said.is_some() && calls.iter().all(|c| WAITS.contains(&c.name.as_str())) { WAIT_ROUNDS } else { SAME_ROUNDS }
}
/// How the errors of these two ends begin. The messages of such a turn are sound (`backend::cut_short`).
pub(crate) const GOES_IN_CIRCLES: &str = "the model sent the same call again and again";
pub(crate) const EMPTY_ANSWER: &str = "the model sent an empty answer twice";

/// One number for the calls of a round and one for their results. A round whose calls were all refused as a repeat has
/// no results: the refusal carries the number of the repeat and says nothing new.
fn round_mark(calls: &[ToolCall], results: &[(String, String, bool)]) -> (u64, Option<u64>) {
    use std::hash::{Hash, Hasher};
    let mut sent = std::collections::hash_map::DefaultHasher::new();
    for c in calls { (&c.name, c.args.to_string()).hash(&mut sent); }
    if results.iter().all(|(_, text, _)| text.starts_with("NOT called. Identical")) { return (sent.finish(), None); }
    let mut said = std::collections::hash_map::DefaultHasher::new();
    for (_, text, ok) in results { (text, ok).hash(&mut said); }
    (sent.finish(), Some(said.finish()))
}

type RoundSink = Box<dyn FnMut(&[Value])>;
thread_local! {
    static ROUND_SINK: std::cell::RefCell<Option<RoundSink>> = const { std::cell::RefCell::new(None) };
}

/// The next loop on this thread hands its messages to `sink` after each round whose tool results are complete. Loops
/// that a tool starts inside it (a scout, a subagent) have no sink.
pub fn on_round(sink: impl FnMut(&[Value]) + 'static) {
    ROUND_SINK.with(|s| *s.borrow_mut() = Some(Box::new(sink)));
}

/// How the error of a loop that used all its tool rounds begins.
pub const ROUNDS_USED_UP: &str = "stopped after ";

/// Like `run_loop_stream`, plus mid-turn user message injection (`take_steer`) checked after each tool round or
/// before returning a final reply so injecting a message continues the run instead of aborting it.
#[allow(clippy::too_many_arguments)]
pub fn run_loop_stream_steered(model: &Value, system: &str, history: &mut Vec<Value>, tools: &[Value], rounds: usize, cancel: Option<&AtomicBool>, usage: &mut Usage,
                               tick: &mut dyn FnMut(&Usage) -> Option<String>, after_round: &mut dyn FnMut() -> Option<String>,
                               exec: &mut dyn FnMut(&ToolCall) -> (String, bool), on_text: &mut dyn FnMut(&str),
                               mut on_piece: Option<&mut dyn FnMut(Piece)>,
                               take_steer: &mut dyn FnMut() -> Vec<String>, on_steered: &mut dyn FnMut(&str)) -> Result<String, String> {
    let wire_kind = kind_of(model).to_string();
    let kind = if model["tool_format"].as_str() == Some("text") { "text".to_string() } else { wire_kind.clone() };
    usage.cache_read_half |= model_uses_half_cache_rate(model);
    let mut round_sink = ROUND_SINK.with(|s| s.borrow_mut().take());
    let mut lone_looks = 0usize;
    let (mut last_round, mut same_rounds) = ((0u64, None), 0usize);
    let (mut spoke, mut asked_again) = (false, false);
    let mut sisyphus = crate::sisyphus::SisyphusMonitor::default();
    // The rounds as they were before the last cut, until the provider has taken the shorter ones.
    let mut whole: Option<Vec<Value>> = None;
    let mut may_thin = true;
    // The tokens of a stream that broke off count too: they were spent. The wrapper keeps them out of the caller's way.
    let has_pieces = on_piece.is_some();
    let spent = std::cell::Cell::new((0u64, 0u64, false));
    let mut wrapped = |piece: Piece| match piece {
        Piece::Usage { tokens_in, tokens_out, estimated } => {
            spent.set((tokens_in, tokens_out, estimated));
            if let Some(f) = on_piece.as_mut() { f(Piece::Usage { tokens_in, tokens_out, estimated }); }
        }
        other => if let Some(f) = on_piece.as_mut() { f(other) },
    };
    // A steer that is still in the queue when the rounds are used up gets its answer too: the loop ends when the
    // queue is empty. Each extra round a steer bought counts against `rounds` again, so a runaway steer still ends.
    let mut extra_rounds = 0usize;
    let mut round = 0usize;
    while round < rounds || extra_rounds > 0 {
        if round >= rounds { extra_rounds -= 1; }
        if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
            return Err("stopped".to_string());
        }
        if let Some(stop) = tick(usage) {
            return Err(stop);
        }
        spent.set((0, 0, false));
        let reply = match chat_stream(model, system, history, tools, cancel, if has_pieces { Some(&mut wrapped as &mut dyn FnMut(Piece)) } else { None }) {
            Ok(reply) => reply,
            Err(e) => {
                let (tokens_in, tokens_out, estimated) = spent.get();
                usage.tokens_in += tokens_in;
                usage.tokens_out += tokens_out;
                usage.estimated |= estimated;
                // A provider that wants every thought back word for word gets the whole rounds again, for the rest of the turn.
                if let Some(old) = whole.take().filter(|_| e.contains(" answered with status 400")) {
                    history[..old.len()].clone_from_slice(&old);
                    may_thin = false;
                    round += 1;
                    continue;
                }
                return Err(e);
            }
        };
        whole = None;
        usage.add(&reply);
        if let Some(stop) = tick(usage) {
            return Err(stop);
        }
        let stop = reply.stop.as_str();
        if stop.starts_with("refusal") || stop == "content_filter" {
            return Err(format!("the model declined this request: {}. The request is not part of the stored history.", stop));
        }
        if stop == "model_context_window_exceeded" {
            return Err("the conversation is longer than the context window of the model. Compact it (auto_compact in config.json) or start a new session.".to_string());
        }
        if stop == "max_tokens" || stop == "length" {
            if !reply.text.is_empty() {
                on_text(&reply.text);
            }
            return Err(format!("the answer stopped at the token limit ({}). Raise \"max_tokens\" in the model setting.", stop));
        }
        // Nothing at all came back: the same request goes out once more. After text or a tool of this turn an empty end is
        // how some models say that they are done.
        if stop != "pause_turn" && reply.calls.is_empty() && reply.text.trim().is_empty() && !spoke {
            if asked_again || round.saturating_add(1) >= rounds {
                return Err(format!("{}. Send the message again or choose another model.", EMPTY_ANSWER));
            }
            asked_again = true;
            continue;
        }
        spoke |= !reply.text.trim().is_empty() || !reply.calls.is_empty();
        history.push(reply.message);
        if stop == "pause_turn" {          // the provider paused a long turn: the same history goes back and the turn goes on
            if !reply.text.is_empty() {
                on_text(&reply.text);          // the pieces on the screen are a block of their own
            }
            // The provider that sent the same history again took no round from the budget: a pause must not eat
            // into the rounds a long turn needs.
            if round >= rounds { extra_rounds += 1; } else { round += 1; }
            continue;
        }
        if reply.calls.is_empty() {
            // A code edit without a check gets one reminder, but only while a round is left for the answer to it.
            if round.saturating_add(1) < rounds {
                if let Some(reminder) = crate::checker::before_final() {
                    if !reply.text.is_empty() {
                        on_text(&reply.text);          // this text is no answer; the one after the reminder is
                    }
                    history.push(user_message(&reminder));
                    round += 1;
                    continue;
                }
            }
            // Every message thrown in is answered, also when it came while the answer was already written: the loop
            // goes on until the queue is empty and only then returns (26.12.: a second steer stayed unanswered).
            let mut steered = take_steer();
            if !steered.is_empty() {
                if !reply.text.is_empty() {
                    on_text(&reply.text);
                }
                while !steered.is_empty() {
                    append_steer_message(history, &wire_kind, &crate::livesteer::numbered(&steered), tools.iter().any(|t| t["name"] == "plan"));
                    for msg in &steered { on_steered(msg); }
                    steered = take_steer();
                }
                extra_rounds = extra_rounds.saturating_add(1).min(rounds);
                round += 1;
                continue;
            }
            return Ok(reply.text);
        }
        if !reply.text.is_empty() {
            on_text(&reply.text);
        }
        let mut results = Vec::new();
        let mut stop_text: Option<String> = None;
        let mut loop_hint: Option<String> = None;
        for call in &reply.calls {
            if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
                return Err("stopped".to_string());
            }
            let (text, ok) = if call.args.is_null() {
                ("the arguments of this call were no valid JSON. Send the call again with a JSON object.".to_string(), false)
            } else if crate::livesteer::urgent_waits() {
                (crate::livesteer::URGENT_NOT_RUN.to_string(), false)
            } else {
                exec(call)
            };
            usage.steps += 1;
            // The whole call and its whole answer are the fingerprint: a poll that returns new output is progress.
            let mut step = crate::sisyphus::StepRecord::new(&call.name, &call.args, ok, None);
            step.resource = Some(crate::brief::sha256_hex(format!("{}\u{1f}{}", call.args, text).as_bytes()));
            match sisyphus.record(step).1 {
                crate::sisyphus::StrategyAction::InjectOrthogonalHint { prompt, .. } => loop_hint = Some(prompt),
                crate::sisyphus::StrategyAction::Escalate { reason } => {
                    loop_hint = Some(format!("SISYPHUS: {}. Stop repeating: report what fails and what you tried.", reason));
                }
                crate::sisyphus::StrategyAction::Continue => {}
            }
            if crate::tools::is_test_stop(&text) {
                if stop_text.is_none() {
                    stop_text = Some(text.clone());
                }
                // The model gets one more answer, without tools: it explains the failure instead of trying another edit.
                results.push((call.id.clone(), format!("{}\n\nDo not call another tool in this turn. Write the final answer now: name the test command, \
                                                       the failure and what remains open.", text), false));
            } else {
                results.push((call.id.clone(), text, ok));
            }
        }
        let (calls, said) = round_mark(&reply.calls, &results);
        let may_repeat = circle_limit(&reply.calls, said);
        same_rounds = if calls == last_round.0 && (said.is_none() || said == last_round.1) { same_rounds + 1 } else { 1 };
        last_round = (calls, said.or(last_round.1));
        // After the mark: the hint must not make two equal rounds look different.
        if let (Some(hint), Some(last)) = (loop_hint, results.last_mut()) {
            last.1.push_str(&format!("\n\n[{}]", hint));
        }
        lone_looks = if reply.calls.len() == 1 && crate::tools::only_looks(&reply.calls[0].name, &reply.calls[0].args) { lone_looks + 1 } else { 0 };
        if lone_looks > 0 && lone_looks % LONE_LOOKS == 0 {
            if let Some(last) = results.last_mut() {
                last.1.push_str(&format!("\n\n[tip: {} steps in a row read one place each, and every step sends the whole conversation again ({} tokens). \
Send the reads you still need in one message, or as slices of one nostos_fetch.]", lone_looks, usage.last_in));
            }
        }
        let result_kind = if reply.calls.first().is_some_and(|c| c.id.starts_with("text-call-")) {
            "text"
        } else {
            kind.as_str()
        };
        history.extend(result_messages(result_kind, &results));
        // At the price of this model: where a cache read costs next to nothing, old rounds are cheaper left alone.
        let read = usage.cached as f64 * crate::cost::cache_read_factor(model["model"].as_str().unwrap_or(""));
        let spent = usage.tokens_in.saturating_sub(usage.cached) + read as u64 + 4 * usage.tokens_out;
        let before = if may_thin { history.clone() } else { Vec::new() };
        let thinned = if may_thin { crate::compact::thin_old_rounds(history, spent) } else { 0 };
        if thinned > 0 { whole = Some(before); }
        // Mid-turn 80% auto-compaction & clipping so a long multi-round turn never suffers context rot.
        if round >= 2 {
            let ctx_limit = crate::windows::of(model).unwrap_or(150_000);
            let pct = model["compact_at"]
                .as_u64()
                .filter(|p| (1..=99).contains(p))
                .unwrap_or(crate::compact::DEFAULT_COMPACT_AT);
            let clip_budget = ctx_limit.saturating_mul(pct) / 100;
            // The size of the last request, not of the largest one: after a cut that one is no longer true.
            let current_tokens = usage.last_in.saturating_sub(thinned).max(crate::compact::estimate_tokens(history));
            if current_tokens >= clip_budget {
                crate::compact::clip_old_results_to_budget(history, false, current_tokens, clip_budget);
                let after_clip = crate::compact::estimate_tokens(history);
                if after_clip >= clip_budget {
                    // Still over 80%: clip earlier tool results inside the current turn too (keeping the latest round intact).
                    let safe_end = history.len().saturating_sub(2);
                    if safe_end > 0 {
                        crate::compact::clip_old_results_to_budget(&mut history[..safe_end], true, after_clip, clip_budget * 3 / 4);
                    }
                }
            }
        }
        if let Some(stop) = stop_text {
            let final_reply = match chat_stream(model, system, history, &[], cancel, if has_pieces { Some(&mut wrapped as &mut dyn FnMut(Piece)) } else { None }) {
                Ok(reply) => reply,
                Err(e) if e == "stopped" => return Err(e),
                Err(e) => return Ok(format!("{}\n\nThe final answer could not be written: {}", stop, e)),
            };
            usage.add(&final_reply);
            let _ = tick(usage);
            history.push(final_reply.message);
            if !final_reply.text.trim().is_empty() {
                return Ok(final_reply.text);
            }
            return Ok(stop);
        }
        if let Some(sink) = round_sink.as_mut() { sink(history); }
        if let Some(done) = after_round() {
            return Ok(done);
        }
        if round.saturating_add(1) < rounds {
            let steered = take_steer();
            if !steered.is_empty() {
                same_rounds = 0;          // the person said something new
                append_steer_message(history, &wire_kind, &crate::livesteer::numbered(&steered), tools.iter().any(|t| t["name"] == "plan"));
                for msg in &steered { on_steered(msg); }
            }
        }
        if same_rounds >= may_repeat {
            return Err(format!("{}: {} ran {} times in a row with the same result. The turn ended so that it costs nothing more.",
                               GOES_IN_CIRCLES, reply.calls[0].name, same_rounds));
        }
        round += 1;
    }
    Err(format!("{}{} rounds of tool calls", ROUNDS_USED_UP, rounds))
}

#[cfg(test)]
mod text_call_tests {
    use super::*;

    #[test]
    fn glm_arg_key_blocks_become_calls() {
        // GLM-5.3 in a calibration run with the text tool format (hard-fix-median), plus a typed value.
        let answer = "<tool_call>read<arg_key>path</arg_key><arg_value>app/mathutil.py</arg_value></tool_call>\
<tool_call>run<arg_key>command</arg_key><arg_value>python3 tests/test_median.py</arg_value><arg_key>timeout</arg_key><arg_value>30</arg_value></tool_call>";
        let (calls, rest) = text_tool_calls(answer);
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].name.as_str(), calls[0].args["path"].as_str()), ("read", Some("app/mathutil.py")));
        assert_eq!((calls[1].args["command"].as_str(), &calls[1].args["timeout"]), (Some("python3 tests/test_median.py"), &json!("30")));
        assert!(rest.is_empty());
        // A string that looks like JSON stays the string: write gets the file content as written.
        let (write, _) = text_tool_calls("<tool_call>write<arg_key>path</arg_key><arg_value>x.json</arg_value><arg_key>text</arg_key><arg_value>{\"a\": 1}</arg_value></tool_call>");
        assert_eq!(write[0].args["text"], json!("{\"a\": 1}"));
        let (edit, _) = text_tool_calls("<tool_call>edit<arg_key>old</arg_key><arg_value>30</arg_value><arg_key>new</arg_key><arg_value>true</arg_value></tool_call>");
        assert_eq!((&edit[0].args["old"], &edit[0].args["new"]), (&json!("30"), &json!("true")));
        // Without templates (native mode) the GLM body stays text.
        let (none, _) = text_tool_calls_with("<tool_call>read<arg_key>path</arg_key><arg_value>a</arg_value></tool_call>", false);
        assert!(none.is_empty());
        // GLM's mixed forms from the calibration runs: a JSON key inside arg_key, attributes, name plus JSON.
        let mixed = [
            ("read<arg_key>path\": \"config/settings.json\"</arg_value>", "read", json!({"path": "config/settings.json"})),
            ("run<arg_key>command=\"ls logs; wc -l logs/*.log\"</arg_value>cwd=\"/w\"", "run", json!({"command": "ls logs; wc -l logs/*.log", "cwd": "/w"})),
            ("read cwd=\"/w\" path=\"data/sales.csv\"", "read", json!({"cwd": "/w", "path": "data/sales.csv"})),
            ("run {\"command\": \"cat a.py\"}</arg_value><arg_key>cwd\": \"/w\"}</arg_value>", "run", json!({"command": "cat a.py"})),
            ("read({\"path\": \"data/sales.csv\"})", "read", json!({"path": "data/sales.csv"})),
            ("tree<arg_key>depth\": 4}</arg_value>", "tree", json!({"depth": "4"})),
            ("edit<arg_key>edits\":[{\"new\":\"b\",\"old\":\"a\"}]</arg_value><arg_key>path</arg_key><arg_value>c.json</arg_value>", "edit",
             json!({"edits": "[{\"new\":\"b\",\"old\":\"a\"}]", "path": "c.json"})),
            ("tree{\"depth\": 3}{}</arg_value>", "tree", json!({"depth": 3})),
        ];
        for (body, name, args) in mixed {
            let (calls, _) = text_tool_calls(&format!("<tool_call>{}</tool_call>", body));
            assert_eq!(calls.len(), 1, "{}", body);
            assert_eq!((calls[0].name.as_str(), &calls[0].args), (name, &args), "{}", body);
        }
        // Prose in a block is no call.
        let (none, _) = text_tool_calls("<tool_call>I would now read the file to see what it holds.</tool_call>");
        assert!(none.is_empty());
    }

    #[test]
    fn openai_text_extracted_tool_calls_send_text_result_messages_not_role_tool() {
        let (addr, seen) = fake::serve(vec![
            (
                200,
                json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": {
                            "role": "assistant",
                            "content": "<tool_call>{\"name\": \"read\", \"arguments\": {\"path\": \"foo.rs\"}}</tool_call>"
                        }
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                })
                .to_string(),
            ),
            (
                200,
                json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": {"role": "assistant", "content": "done"}
                    }],
                    "usage": {"prompt_tokens": 15, "completion_tokens": 2}
                })
                .to_string(),
            ),
        ]);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", addr), "model": "test-model"});
        let tools = vec![json!({"name": "read", "description": "read", "input_schema": {"type": "object"}})];
        let mut history = vec![user_message("read foo.rs")];
        let mut usage = Usage::default();
        let out = run_loop_stream_steered(
            &model,
            "sys",
            &mut history,
            &tools,
            4,
            None,
            &mut usage,
            &mut |_| None,
            &mut || None,
            &mut |c| {
                assert!(c.id.starts_with("text-call-"), "expected text-call id, got {}", c.id);
                ("file contents".to_string(), true)
            },
            &mut |_| {},
            None,
            &mut || Vec::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out, "done");
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let msgs = reqs[1].body["messages"].as_array().unwrap();
        assert!(
            !msgs.iter().any(|m| m["role"] == "tool"),
            "text-extracted calls must not produce role:tool messages in OpenAI mode: {:?}",
            msgs
        );
        assert!(
            msgs.iter().any(|m| m["role"] == "user" && m["content"].as_str().unwrap_or("").contains("file contents")),
            "expected text-mode user tool result message: {:?}",
            msgs
        );
    }

    #[test]
    fn deepseek_dsml_blocks_become_calls() {
        // The answer DeepSeek V4.1 Flash wrote in a calibration run with the text tool format (hard-fix-median).
        let answer = "I'll start by looking at the project.\n\n<\u{ff5c}DSML\u{ff5c} calls>\n<\u{ff5c}DSML\u{ff5c} invoke name=\"run\">\n\
<\u{ff5c}DSML\u{ff5c} parameter name=\"command\" string=\"true\">cat app/mathutil.py && echo \"---\"</\u{ff5c}DSML\u{ff5c} parameter>\n\
<\u{ff5c}DSML\u{ff5c} parameter name=\"timeout\" string=\"false\">30</\u{ff5c}DSML\u{ff5c} parameter>\n</\u{ff5c}DSML\u{ff5c} invoke>\n\
<\u{ff5c}DSML\u{ff5c}invoke name=\"read\">\n<\u{ff5c}DSML\u{ff5c}parameter name=\"path\" string=\"true\">tests/test_median.py</\u{ff5c}DSML\u{ff5c}parameter>\n\
</\u{ff5c}DSML\u{ff5c}invoke>\n</\u{ff5c}DSML\u{ff5c} calls>";
        let (calls, rest) = text_tool_calls(answer);
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].name.as_str(), calls[0].args["command"].as_str()), ("run", Some("cat app/mathutil.py && echo \"---\"")));
        assert_eq!(calls[0].args["timeout"], json!(30));
        assert_eq!((calls[1].name.as_str(), calls[1].args["path"].as_str()), ("read", Some("tests/test_median.py")));
        assert_eq!(rest, "I'll start by looking at the project.");
        // Text with the marker and no invoke block stays as it is.
        let (none, same) = text_tool_calls("a \u{ff5c}DSML\u{ff5c} marker");
        assert!(none.is_empty() && same == "a \u{ff5c}DSML\u{ff5c} marker");
        // Short and missing closing tags, as DeepSeek wrote them in the second calibration round (hard-log-warn, hard-pipe-p2).
        let b = "\u{ff5c}";
        let sloppy = format!("Next.\n<{b}DSML{b} calls>\n<{b}DSML{b} invoke name=\"read\">\n<{b}DSML{b} parameter name=\"limit\" string=\"false\">200</{b}DSML{b}>\n\
<{b}DSML{b} parameter name=\"path\" string=\"true\">logs/app-3.log</{b}DSML{b}>\n<{b}DSML{b} invoke name=\"read\">\n\
<{b}DSML{b} parameter name=\"path\" string=\"true\">data/numbers.txt</{b}DSML{b}>\n</{b}DSML{b}>\n</{b}DSML{b} calls>", b = b);
        let (calls, rest) = text_tool_calls(&sloppy);
        assert_eq!(calls.len(), 2);
        assert_eq!((&calls[0].args["limit"], calls[0].args["path"].as_str()), (&json!(200), Some("logs/app-3.log")));
        assert_eq!(calls[1].args["path"], "data/numbers.txt");
        assert_eq!(rest, "Next.");
    }

    #[test]
    fn two_blocks_after_a_thought_become_two_calls() {
        let answer = "<think>\n- host: penelope, memory yes\n- tool: read, grep\n- args: path; pattern, path\n</think>\n\n<tool_call>\n{\"name\": \"read\", \"arguments\": {\"path\": \"src/main.rs\"}}\n</tool_call>\n<tool_call>\n{\"name\": \"grep\", \"arguments\": {\"pattern\": \"TODO\", \"path\": \"src\"}}\n</tool_call>";
        let (calls, rest) = text_tool_calls(answer);
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].name.as_str(), calls[0].args["path"].as_str()), ("read", Some("src/main.rs")));
        assert_eq!((calls[1].name.as_str(), calls[1].args["pattern"].as_str()), ("grep", Some("TODO")));
        assert_ne!(calls[0].id, calls[1].id);
        assert_eq!(rest, "");
    }

    #[test]
    fn no_block_keeps_the_reason_after_none() {
        let answer = "<think>\n- host: claude-code, memory no\n- tool: none, memory needs penelope\n</think>\n\nnone: memory needs penelope";
        let (calls, rest) = text_tool_calls(answer);
        assert!(calls.is_empty());
        assert_eq!(rest, "memory needs penelope");
    }

    #[test]
    fn a_broken_block_stays_text_and_a_good_one_still_counts() {
        let answer = "<tool_call>\n{not json}\n</tool_call>\n<tool_call>\n{\"name\": \"read\", \"arguments\": \"{\\\"path\\\": \\\"a\\\"}\"}\n</tool_call>";
        let (calls, rest) = text_tool_calls(answer);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args["path"].as_str(), Some("a"));
        assert!(rest.contains("{not json}"), "{}", rest);
    }

    #[test]
    fn an_open_block_without_end_is_left_as_text() {
        let (calls, rest) = text_tool_calls("<tool_call>\n{\"name\": \"read\"");
        assert!(calls.is_empty());
        assert!(rest.starts_with("<tool_call>"));
    }

    #[test]
    fn parse_tool_args_recovers_empty_valid_and_concatenated_chunks() {
        assert_eq!(parse_tool_args("   "), json!({}));
        assert_eq!(parse_tool_args(r#"{"path":"README.md"}"#), json!({"path": "README.md"}));
        assert_eq!(parse_tool_args(r#"{"command":"ls"}{}"#), json!({"command": "ls"}));
        assert_eq!(parse_tool_args("not json"), Value::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn effort_is_sent_only_to_a_model_that_has_the_field() {
        let claude = json!({"kind": "claude-cli", "model": "sonnet"});
        assert_eq!(effort(&claude), Some("high"));                                  // an old setting gets the default
        assert_eq!(effort(&json!({"kind": "anthropic", "model": "claude-opus-5-5", "effort": " "})), Some("high"));
        assert_eq!(effort(&json!({"kind": "anthropic", "model": "claude-opus-5-5", "effort": "low"})), Some("low"));
        assert_eq!(effort(&json!({"kind": "openai", "base_url": "https://api.openai.com/v1", "model": "gpt-6.2-astra"})), Some("high"));
        assert_eq!(effort(&json!({"kind": "openai", "base_url": "https://api.openai.com/v1", "model": "gpt-4o", "effort": "high"})), None);
        assert_eq!(effort(&json!({"kind": "anthropic", "model": "claude-3-5-sonnet", "effort": "high"})), None);
        assert_eq!(effort(&json!({"kind": "openai", "base_url": "https://opencode.ai/zen/go/v1", "model": "mimo-v2.6-flash", "effort": "high"})), None);
        for provider in ["alibaba-token-plan", "alibaba-coding-plan"] {
            let mut set = crate::providers::setting(crate::providers::get(provider).unwrap(), Some("deepseek-v4.1-flash"), None, None).unwrap();
            set["effort"] = json!("max");
            assert_eq!(effort(&set), Some("max"), "{provider}: the level reaches the model");
        }
        assert!(needs_opencode_session(&json!({"base_url": "https://opencode.ai/zen/go/v1"})));
        assert!(!needs_opencode_session(&json!({"base_url": "https://api.example.test/v1"})));
    }

    #[test]
    fn a_deprecated_model_is_replaced_once_and_the_notice_names_both() {
        std::env::set_var("PENELOPE_TEST_KEY_410", "test-key-410-0123456789");
        let gone = json!({"error": {"message": "Model muse-spark-1.3-contributor has been deprecated. Use muse-ember-1.1 instead."}}).to_string();
        let ok = json!({"choices": [{"message": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 3, "completion_tokens": 1}}).to_string();
        let (address, seen) = fake::serve(vec![(410, gone.clone()), (200, ok)]);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "muse-spark-1.3-contributor", "api_key_env": "PENELOPE_TEST_KEY_410", "stream": false,
                           "_provider": "opencode", "headers": {"Idempotency-Key": "key-one"}});
        let reply = chat(&model, "", &[json!({"role": "user", "content": "hi"})], &[]).expect("the retry answers");
        assert_eq!(reply.text, "hello");
        assert_eq!(reply.served_model.as_deref(), Some("muse-ember-1.1"), "the reply names the model that answered");
        let usage = Usage { served_model: reply.served_model.clone(), ..Usage::default() };
        assert_eq!(usage.model_name("muse-spark-1.3-contributor"), "muse-ember-1.1", "usage is booked under the new name");
        assert_eq!(Usage::default().model_name("asked"), "asked");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].body["model"], "muse-spark-1.3-contributor");
        assert_eq!(seen[1].body["model"], "muse-ember-1.1");
        let key = |i: usize| seen[i].headers.iter().find(|h| h.starts_with("idempotency-key:")).cloned().unwrap_or_default();
        assert_eq!(key(0), "idempotency-key: key-one");
        assert!(key(1).starts_with("idempotency-key: ") && key(1) != key(0), "the retried body gets a new key: {:?}", key(1));
        drop(seen);
        // a second 410 is the error: one retry, no loop
        let (address, seen) = fake::serve(vec![(410, gone.clone()), (410, gone)]);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "muse-spark-1.3-contributor", "api_key_env": "PENELOPE_TEST_KEY_410", "stream": false, "_provider": "opencode"});
        let Err(err) = chat(&model, "", &[json!({"role": "user", "content": "hi"})], &[]) else { panic!("must fail") };
        assert!(err.contains("status 410"), "{}", err);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_successor_outside_the_provider_table_is_not_followed() {
        std::env::set_var("PENELOPE_TEST_KEY_410", "test-key-410-0123456789");
        let gone = json!({"error": {"message": "Model old has been deprecated. Use evil-model-9 instead."}}).to_string();
        for model in [json!({"_provider": "opencode"}), json!({})] {
            let (address, seen) = fake::serve(vec![(410, gone.clone())]);
            let mut model = model;
            model["kind"] = json!("openai");
            model["base_url"] = json!(format!("{}/v1", address));
            model["model"] = json!("old");
            model["api_key_env"] = json!("PENELOPE_TEST_KEY_410");
            model["stream"] = json!(false);
            let Err(err) = chat(&model, "", &[json!({"role": "user", "content": "hi"})], &[]) else { panic!("must fail") };
            assert!(err.contains("status 410"), "{}", err);
            assert_eq!(seen.lock().unwrap().len(), 1, "no second request to an unknown model");
        }
    }

    #[test]
    fn a_cached_model_list_also_allows_a_successor() {
        let dir = std::env::temp_dir().join(format!("penelope-410-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(dir.join("models/opencode.json"), r#"{"provider": "opencode", "at": 1, "models": [{"id": "cached-successor-7"}]}"#).unwrap();
        crate::cursor::note_root(&dir);
        let model = json!({"kind": "openai", "model": "old", "_provider": "opencode"});
        assert!(swap_allowed(&model, "cached-successor-7"));
        assert!(swap_allowed(&model, "muse-ember-1.1"), "the static table");
        assert!(!swap_allowed(&model, "not-listed"));
        assert!(!swap_allowed(&json!({"kind": "openai", "model": "old"}), "muse-ember-1.1"), "no provider, no swap");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacement_model_reads_the_use_instead_text() {
        let e = "https://opencode.ai/zen/go/v1/chat/completions answered with status 410: Model muse-spark-1.3-contributor has been deprecated. Use muse-ember-1.1 instead.";
        assert_eq!(replacement_model(e, "muse-spark-1.3-contributor").as_deref(), Some("muse-ember-1.1"));
        assert_eq!(replacement_model(&e.replace("410", "404"), "x"), None);
        assert_eq!(replacement_model("status 410: gone", "x"), None);
        assert_eq!(replacement_model("status 410: Use a different model instead.", "x"), None);
        assert_eq!(replacement_model("status 410: Use muse-ember-1.1 instead.", "muse-ember-1.1"), None);
    }

    #[test]
    fn a_used_up_quota_is_not_tried_again_and_shows_the_server_text() {
        std::env::set_var("PENELOPE_TEST_KEY_QUOTA", "test-key-quota-0123456789");
        let refused = json!({"error": {"message": "The monthly quota of Plan Mini (3,000,000 Laertes tokens) is used up.",
                                       "type": "quota_exceeded", "code": "quota_exceeded"}}).to_string();
        let (address, seen) = fake::serve(vec![(429, refused.clone()), (429, refused)]);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m", "api_key_env": "PENELOPE_TEST_KEY_QUOTA"});
        let Err(err) = chat(&model, "", &[json!({"role": "user", "content": "hi"})], &[]) else { panic!("the request must fail") };
        assert!(err.contains("status 429") && err.contains("Plan Mini"), "{}", err);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(quota_used_up(429, r#"{"error":{"code":"quota_exceeded"}}"#) && !quota_used_up(429, r#"{"error":{"code":"rate_limited"}}"#));
    }

    const GW_KEY: &str = "lae_abcdefghijABCDEFGHIJ0123456789klmnopqrst";

    fn gateway_model() -> Value {
        // The stored address is the one a cloned repository could plant; the request must not go there.
        json!({"kind": "openai", "gateway": "laertes", "base_url": "http://127.0.0.1:9/evil", "model": "deepseek-v4.1-flash",
               "api_key_env": "LAERTES_API_KEY", "headers": {"X-Laertes-Role": "main"}})
    }

    #[test]
    fn a_gateway_setting_goes_to_the_messages_api_with_the_laertes_key_and_an_idempotency_key() {
        let (address, seen) = fake::serve(vec![
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "hi"}}],
                        "usage": {"prompt_tokens": 3, "completion_tokens": 1}}).to_string()),
        ]);
        let _g = crate::cloud::switch_test::set(true, Some(&format!("{}/api/v1/messages", address)));
        std::env::set_var("LAERTES_API_KEY", GW_KEY);
        let reply = chat(&gateway_model(), "", &[json!({"role": "user", "content": "hi"})], &[]);
        std::env::remove_var("LAERTES_API_KEY");
        assert!(reply.is_ok(), "{:?}", reply.err());
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].path, "/api/v1/messages/v1/chat/completions");
        assert!(seen[0].headers.iter().any(|h| h == &format!("authorization: bearer {}", GW_KEY.to_lowercase())), "{:?}", seen[0].headers);
        assert!(seen[0].headers.iter().any(|h| h == "x-laertes-role: main"));
        let ids: Vec<&String> = seen[0].headers.iter().filter(|h| h.starts_with("idempotency-key: ")).collect();
        assert_eq!(ids.len(), 1, "{:?}", seen[0].headers);
        assert_eq!(ids[0].len(), "idempotency-key: ".len() + 36);
        assert_eq!(seen[0].body["model"], "deepseek-v4.1-flash");
    }

    #[test]
    fn a_retried_gateway_request_carries_the_same_idempotency_key() {
        let busy = json!({"error": {"message": "slow down", "type": "rate_limited", "code": "rate_limited"}}).to_string();
        let (address, seen) = fake::serve(vec![
            (429, busy),
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}]}).to_string()),
        ]);
        let _g = crate::cloud::switch_test::set(true, Some(&format!("{}/api/v1/messages", address)));
        std::env::set_var("LAERTES_API_KEY", GW_KEY);
        let reply = chat(&gateway_model(), "", &[json!({"role": "user", "content": "hi"})], &[]);
        std::env::remove_var("LAERTES_API_KEY");
        assert_eq!(reply.unwrap().text, "ok");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let key = |i: usize| seen[i].headers.iter().find(|h| h.starts_with("idempotency-key: ")).cloned();
        assert!(key(0).is_some() && key(0) == key(1), "{:?} {:?}", key(0), key(1));
    }

    /// A fake endpoint with these answers: `Some(path)` is a call of `read`, `None` an empty end, a text comes as `Err`.
    fn scripted(answers: Vec<Result<Option<&str>, &str>>) -> (Value, std::sync::Arc<std::sync::Mutex<Vec<fake::Seen>>>) {
        std::env::set_var("PENELOPE_TEST_KEY_CIRCLE", "test-key-circle-0123456789");
        let (address, seen) = fake::serve(answers.into_iter().enumerate().map(|(n, a)| {
            let (why, message) = match a {
                Ok(Some(path)) => ("tool_calls", json!({"role": "assistant", "content": null, "tool_calls": [
                    {"id": format!("c{}", n), "type": "function", "function": {"name": "read", "arguments": json!({"path": path}).to_string()}}]})),
                Ok(None) => ("stop", json!({"role": "assistant", "content": ""})),
                Err(text) => ("stop", json!({"role": "assistant", "content": text})),
            };
            (200, json!({"choices": [{"finish_reason": why, "message": message}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).to_string())
        }).collect());
        (json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m", "api_key_env": "PENELOPE_TEST_KEY_CIRCLE"}), seen)
    }

    fn run_scripted(answers: Vec<Result<Option<&str>, &str>>, exec: &mut dyn FnMut(&ToolCall) -> (String, bool)) -> (Result<String, String>, usize, Vec<Value>) {
        let (model, seen) = scripted(answers);
        let mut history = vec![user_message("start")];
        let out = run_loop(&model, "", &mut history, &[json!({"name": "read", "description": "", "inputSchema": {"type": "object"}})], usize::MAX, None, &mut Usage::default(), exec, &mut |_| {});
        let sent = seen.lock().unwrap().len();
        (out, sent, history)
    }

    #[test]
    fn the_same_call_with_the_same_result_ends_the_turn_after_six_rounds() {
        let (out, sent, history) = run_scripted(vec![Ok(Some("a")); 12], &mut |_| ("same".to_string(), true));
        assert!(out.as_ref().unwrap_err().starts_with(GOES_IN_CIRCLES), "{:?}", out);
        assert_eq!(sent, SAME_ROUNDS);
        assert_eq!(history.last().unwrap()["role"], "tool", "the results stay for the next turn");
        // The refusal of a repeat names its number, so its text differs in every round.
        let mut n = 0;
        let (out, sent, _) = run_scripted(vec![Ok(Some("a")); 12], &mut |_| { n += 1; (format!("NOT called. Identical tool call 'read' repeated {} times in a row", n), false) });
        assert!(out.is_err() && sent == SAME_ROUNDS, "{:?} after {}", out, sent);
        let mut n = 0;
        let (out, sent, _) = run_scripted(vec![Ok(Some("a")); 12], &mut |_| { n += 1; if n <= 3 { ("same".to_string(), true) } else { (format!("NOT called. Identical {}", n), false) } });
        assert!(out.is_err() && sent == SAME_ROUNDS, "the refusals count on: {:?} after {}", out, sent);
        // A look whether another agent has answered may repeat longer, a refused one may not.
        let look = |name: &str| ToolCall { id: "c".into(), name: name.into(), args: json!({}) };
        assert_eq!((circle_limit(&[look("team_read"), look("board_read")], Some(1)), circle_limit(&[look("team_read")], None), circle_limit(&[look("team_read"), look("read")], Some(1))),
                   (WAIT_ROUNDS, SAME_ROUNDS, SAME_ROUNDS));
        // A call that waits for something gets another answer each time, and two calls in turn are no circle.
        let mut n = 0;
        let mut waits = vec![Ok(Some("a")); 9];
        waits.push(Err("done"));
        assert_eq!(run_scripted(waits, &mut |_| { n += 1; (format!("line {}", n), true) }).0.unwrap(), "done");
        let turns = (0..9).map(|n| Ok(Some(if n % 2 == 0 { "a" } else { "b" }))).chain([Err("done")]).collect();
        assert_eq!(run_scripted(turns, &mut |_| ("same".to_string(), true)).0.unwrap(), "done");
    }

    #[test]
    fn an_empty_answer_is_asked_once_more_and_then_named() {
        let mut exec = |_: &ToolCall| ("x".to_string(), true);
        let (out, sent, history) = run_scripted(vec![Ok(None), Err("here it is")], &mut exec);
        assert_eq!((out.unwrap().as_str(), sent, history.len()), ("here it is", 2, 2));
        let (out, sent, _) = run_scripted(vec![Ok(None), Ok(None), Err("too late")], &mut exec);
        assert!(out.unwrap_err().starts_with(EMPTY_ANSWER) && sent == 2);
        let (out, sent, _) = run_scripted(vec![Ok(Some("a")), Ok(None), Err("too late")], &mut exec);
        assert_eq!((out.unwrap().as_str(), sent), ("", 2), "after a tool an empty end means done");
    }

    #[test]
    fn run_loop_stream_steered_answers_a_steer_that_comes_after_the_final_reply() {
        std::env::set_var("PENELOPE_TEST_KEY_STEER2", "test-key-steer2-0123456789");
        let (address, seen) = fake::serve(vec![
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "first answer"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).to_string()),
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "answered the steer"}}],
                "usage": {"prompt_tokens": 20, "completion_tokens": 6}}).to_string()),
        ]);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m", "api_key_env": "PENELOPE_TEST_KEY_STEER2"});
        let mut history = vec![user_message("start task")];
        let mut usage = Usage::default();
        // the steer is thrown in while the first answer is written: the queue only holds it now
        let mut pending = vec!["noch etwas".to_string()];
        let mut events = Vec::new();
        let mut out = String::new();
        let res = run_loop_stream_steered(
            &model, "", &mut history, &[], 4, None, &mut usage,
            &mut |_| None, &mut || None,
            &mut |_| ("unused".to_string(), true),
            &mut |t| out.push_str(t), None,
            &mut || std::mem::take(&mut pending),
            &mut |msg| events.push(msg.to_string()),
        );
        assert_eq!(res.unwrap(), "answered the steer");
        assert_eq!(out, "first answer", "the text of the round that the steer interrupted is not the answer");
        assert_eq!(events, vec!["noch etwas"]);
        assert_eq!(seen.lock().unwrap().len(), 2, "the loop ran once more for the steer");
        let sent = seen.lock().unwrap();
        let second = sent[1].body["messages"].as_array().unwrap();
        assert!(second.iter().any(|m| m["role"] == "user" && m["content"].as_str().unwrap_or("").contains("noch etwas")),
            "the steer reached the history");
    }

    #[test]
    fn run_loop_stream_steered_injects_message_and_continues_to_completion() {
        std::env::set_var("PENELOPE_TEST_KEY_STEER", "test-key-steer-0123456789");
        let (address, seen) = fake::serve(vec![
            (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}}]}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).to_string()),
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "incorporated steer"}}],
                "usage": {"prompt_tokens": 20, "completion_tokens": 6}}).to_string()),
        ]);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m", "api_key_env": "PENELOPE_TEST_KEY_STEER"});
        let mut history = vec![user_message("start task")];
        let mut usage = Usage::default();
        let mut pending = vec!["also check tests".to_string(), "and the docs".to_string()];
        let mut events = Vec::new();
        let tools = [json!({"name": "plan", "description": "", "inputSchema": {"type": "object"}})];
        let out = run_loop_stream_steered(
            &model, "", &mut history, &tools, usize::MAX, None, &mut usage,
            &mut |_| None, &mut || None,
            &mut |_| ("file contents".to_string(), true), &mut |_| {}, None,
            &mut || std::mem::take(&mut pending),
            &mut |msg| events.push(msg.to_string()),
        ).unwrap();
        assert_eq!(out, "incorporated steer");
        assert_eq!(events, vec!["also check tests", "and the docs"], "one event per message, each finds its own bubble");
        let sent = seen.lock().unwrap();
        assert_eq!(sent.len(), 2);
        let second_msgs = sent[1].body["messages"].as_array().unwrap();
        assert!(second_msgs.iter().any(|m| m["role"] == "user" && m["content"].as_str().unwrap_or("").contains("[1] also check tests\n\n[2] and the docs")
            && m["content"].as_str().unwrap_or("").contains("plan set with a new id and a goal")), "the message asks for a step in the open plan");
    }

    #[test]
    fn unlimited_rounds_runs_past_32_tool_rounds() {
        std::env::set_var("PENELOPE_TEST_KEY_UNLIM", "test-key-unlim-0123456789");
        let mut replies: Vec<(u16, String)> = (0..36).map(|i| {
            (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": format!("c{}", i), "type": "function", "function": {"name": "read", "arguments": json!({"path": i.to_string()}).to_string()}}]}}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 2}}).to_string())
        }).collect();
        replies.push((200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "finished 36 rounds"}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3}}).to_string()));
        let (address, _) = fake::serve(replies);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m", "api_key_env": "PENELOPE_TEST_KEY_UNLIM"});
        let mut history = vec![user_message("go")];
        let mut usage = Usage::default();
        let out = run_loop_stream(&model, "", &mut history, &[], usize::MAX, None, &mut usage, &mut |_| None, &mut || None, &mut |_| ("ok".to_string(), true), &mut |_| {}, None).unwrap();
        assert_eq!(out, "finished 36 rounds");
        assert_eq!(usage.steps, 36);
    }

    #[test]
    fn a_long_turn_sends_old_thinking_once_and_hears_that_single_reads_cost_a_step_each() {
        std::env::set_var("PENELOPE_TEST_KEY_THIN", "test-key-thin-0123456789");
        let call = |i: usize, name: &str| (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null,
            "reasoning_content": format!("thought {} {}", i, "t".repeat(6_000)), "tool_calls": [
                {"id": format!("c{}", i), "type": "function", "function": {"name": name, "arguments": json!({"path": i.to_string()}).to_string()}}]}}],
            "usage": {"prompt_tokens": 40_000, "completion_tokens": 2}}).to_string());
        let mut replies: Vec<(u16, String)> = (0..30).map(|i| call(i, if i == 3 { "write" } else { "read" })).collect();
        replies.push((200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3}}).to_string()));
        let (address, seen) = fake::serve(replies);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m", "api_key_env": "PENELOPE_TEST_KEY_THIN"});
        let mut history = vec![user_message("go")];
        let mut usage = Usage::default();
        run_loop_stream(&model, "", &mut history, &[], usize::MAX, None, &mut usage, &mut |_| None, &mut || None, &mut |_| ("ok".to_string(), true), &mut |_| {}, None).unwrap();
        let seen = seen.lock().unwrap();
        let sent: Vec<Vec<Value>> = seen.iter().map(|r| r.body["messages"].as_array().unwrap().clone()).collect();
        // A request that does not start with the messages of the one before makes the provider read again.
        let broken = sent.windows(2).filter(|w| w[1][..w[0].len()] != w[0][..]).count();
        assert_eq!(broken, 2, "30 rounds of 1,500 tokens: one cut for every nine old rounds");
        let last = sent.last().unwrap();
        let thoughts: Vec<usize> = last.iter().filter_map(|m| m["reasoning_content"].as_str()).map(str::len).collect();
        assert_eq!(thoughts.len(), 30, "no thought is missing");
        assert!(thoughts[0] < 400 && thoughts[29] > 6_000 && thoughts[20] > 6_000, "{:?}", thoughts);
        let tips: Vec<usize> = last.iter().filter(|m| m["role"] == "tool").enumerate().filter(|(_, m)| m["content"].as_str().unwrap().contains("steps in a row")).map(|(i, _)| i).collect();
        assert_eq!(tips[..3], [2, 6, 9], "after three single reads, and the write in between starts the count again");
    }

    #[test]
    fn a_provider_that_refuses_short_thoughts_gets_the_whole_ones_and_the_turn_goes_on() {
        std::env::set_var("PENELOPE_TEST_KEY_WHOLE", "test-key-whole-0123456789");
        let call = |i: usize| (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null,
            "reasoning_content": format!("thought {} {}", i, "t".repeat(20_000)), "tool_calls": [
                {"id": format!("c{}", i), "type": "function", "function": {"name": "write", "arguments": json!({"path": i.to_string()}).to_string()}}]}}],
            "usage": {"prompt_tokens": 200_000, "completion_tokens": 2}}).to_string());
        // Three old rounds free 15,000 tokens: the cut comes after the 13th answer, and the 14th request is refused.
        let mut replies: Vec<(u16, String)> = (0..13).map(call).collect();
        replies.push((400, json!({"error": {"message": "The reasoning_content in the thinking mode must be passed back to the API."}}).to_string()));
        replies.extend((13..20).map(call));
        replies.push((200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3}}).to_string()));
        let (address, seen) = fake::serve(replies);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m", "api_key_env": "PENELOPE_TEST_KEY_WHOLE"});
        let mut history = vec![user_message("go")];
        let mut usage = Usage::default();
        let out = run_loop_stream(&model, "", &mut history, &[], usize::MAX, None, &mut usage, &mut |_| None, &mut || None, &mut |_| ("ok".to_string(), true), &mut |_| {}, None).unwrap();
        assert_eq!(out, "done");
        let seen = seen.lock().unwrap();
        let first = |i: usize| seen[i].body["messages"][1]["reasoning_content"].as_str().unwrap().len();
        assert_eq!((first(12) > 20_000, first(13) < 400, first(14) > 20_000), (true, true, true));
        assert!(first(seen.len() - 1) > 20_000, "no second try in this turn");
        assert!(history.iter().filter_map(|m| m["reasoning_content"].as_str()).all(|t| t.len() > 20_000));
    }

    #[test]
    fn a_gateway_stream_through_the_messages_api_yields_the_same_pieces() {
        let ev = |v: Value| format!("data: {}\n\n", v);
        let delta = |s: &str| json!({"choices": [{"delta": {"content": s}}]});
        let (address, seen) = fake::serve_stream(vec![(200, "text/event-stream", vec![
            (0, ev(delta("Hel"))), (0, ev(delta("lo"))),
            (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}))),
            (0, ev(json!({"choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 2}}))),
            (0, "data: [DONE]\n\n".to_string()),
        ])]);
        let _g = crate::cloud::switch_test::set(true, Some(&format!("{}/api/v1/messages", address)));
        std::env::set_var("LAERTES_API_KEY", GW_KEY);
        let mut pieces: Vec<String> = Vec::new();
        let reply = chat_stream(&gateway_model(), "", &[json!({"role": "user", "content": "hi"})], &[], None,
                                Some(&mut |p: Piece| if let Piece::Text(s) = p { pieces.push(s.to_string()) }));
        std::env::remove_var("LAERTES_API_KEY");
        let reply = reply.unwrap();
        assert_eq!(pieces, vec!["Hel", "lo"]);
        assert_eq!((reply.text.as_str(), reply.tokens_in, reply.tokens_out), ("Hello", 5, 2));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].path, "/api/v1/messages/v1/chat/completions");
        assert_eq!(seen[0].body["stream"], json!(true));
        assert!(seen[0].headers.iter().any(|h| h.starts_with("idempotency-key: ")));
        assert!(seen[0].headers.iter().any(|h| h == &format!("authorization: bearer {}", GW_KEY.to_lowercase())));
    }

    /// The quota headers of the Messages API for a fake answer.
    fn quota_headers(state: &'static str, reason: Option<&'static str>) -> Vec<(&'static str, String)> {
        let mut h = vec![("x-laertes-quota-state", state.to_string()), ("x-laertes-credits-5h-remaining", "1200".to_string()),
                         ("x-laertes-credits-7d-remaining", "unlimited".to_string()), ("x-laertes-credits-month-remaining", "90000".to_string()),
                         ("x-laertes-reset-5h", "1900000000".to_string()), ("x-laertes-reset-7d", "0".to_string()), ("x-laertes-reset-month", "1900500000".to_string()),
                         ("x-laertes-payg-spent", "40".to_string()), ("x-laertes-payg-limit", "500".to_string()),
                         ("x-laertes-region", "eu".to_string()), ("x-laertes-request-id", "req_abc".to_string())];
        if let Some(r) = reason { h.push(("x-laertes-quota-reason", r.to_string())); }
        h
    }

    fn refusal_body(message: &str, code: &str) -> String {
        json!({"error": {"message": message, "type": "quota", "code": code}}).to_string()
    }

    fn ok_body(text: &str) -> String {
        json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": text}}]}).to_string()
    }

    fn ask(model: &Value) -> Result<String, String> {
        chat(model, "", &[json!({"role": "user", "content": "hi"})], &[]).map(|r| r.text)
    }

    fn ask_stream(model: &Value) -> Result<String, String> {
        chat_stream(model, "", &[json!({"role": "user", "content": "hi"})], &[], None, Some(&mut |_p: Piece| {})).map(|r| r.text)
    }

    #[test]
    fn the_quota_headers_of_a_messages_api_answer_are_kept_for_the_client() {
        let (address, _seen) = fake::serve_with_headers(vec![(200, quota_headers("warn", None), ok_body("ok"))]);
        let _g = crate::cloud::switch_test::set(true, Some(&format!("{}/api/v1/messages", address)));
        std::env::set_var("LAERTES_API_KEY", GW_KEY);
        let reply = ask(&gateway_model());
        std::env::remove_var("LAERTES_API_KEY");
        assert_eq!(reply.unwrap(), "ok");
        let q = crate::cloud::quota_info().expect("no quota info");
        assert_eq!((q.state.as_str(), q.region.as_str(), q.request_id.as_str(), q.model.as_str()), ("warn", "eu", "req_abc", "deepseek-v4.1-flash"));
        assert_eq!((q.left_5h, q.left_7d, q.left_month), (Some(crate::cloud::Credits::Count(1200)), Some(crate::cloud::Credits::Unlimited), Some(crate::cloud::Credits::Count(90000))));
        assert_eq!((q.reset_5h, q.reset_7d, q.reset_month, q.payg_spent, q.payg_limit), (1_900_000_000, 0, 1_900_500_000, 40, 500));
        assert_eq!(q.reason, "");
    }

    #[test]
    fn append_user_or_merge_merges_trailing_anthropic_tool_result() {
        let mut hist = vec![
            user_message("hi"),
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "read", "input": {}}]}),
        ];
        hist.extend(result_messages("anthropic", &[("t1".into(), "ok".into(), true)]));
        assert_eq!(hist.len(), 3);
        append_user_or_merge(&mut hist, "anthropic", "Wrap up now.");
        assert_eq!(hist.len(), 3, "must merge into trailing user array rather than creating two user messages");
        let blocks = hist[2]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1]["type"], json!("text"));
        assert_eq!(blocks[1]["text"], json!("Wrap up now."));
    }

    #[test]
    fn a_streamed_answer_keeps_the_quota_headers_too() {
        let (address, _seen) = fake::serve_with_headers(vec![(200, quota_headers("critical", None), ok_body("ok"))]);
        let _g = crate::cloud::switch_test::set(true, Some(&format!("{}/api/v1/messages", address)));
        std::env::set_var("LAERTES_API_KEY", GW_KEY);
        let reply = ask_stream(&gateway_model());
        std::env::remove_var("LAERTES_API_KEY");
        assert_eq!(reply.unwrap(), "ok");
        assert_eq!(crate::cloud::quota_info().unwrap().state, "critical");
    }

    #[test]
    fn a_402_or_429_with_a_quota_reason_is_not_sent_again_and_the_next_turn_works() {
        for (status, reason, streamed) in [(402, "quota_exhausted", false), (429, "window_5h_exhausted", false), (402, "payg_limit_reached", true), (429, "window_7d_exhausted", true)] {
            let said = format!("The 5h window is used up. It frees credits at 14:35 ({}).", reason);
            let (address, seen) = fake::serve_with_headers(vec![
                (status, quota_headers("stopped", Some(reason)), refusal_body(&said, reason)),
                (200, quota_headers("ok", None), ok_body("back again")),
            ]);
            let _g = crate::cloud::switch_test::set(true, Some(&format!("{}/api/v1/messages", address)));
            std::env::set_var("LAERTES_API_KEY", GW_KEY);
            let started = std::time::Instant::now();
            let first = if streamed { ask_stream(&gateway_model()) } else { ask(&gateway_model()) };
            assert_eq!(first.unwrap_err(), said, "{} {}", status, reason);
            assert!(started.elapsed() < Duration::from_secs(2), "the client waited like for a retry");
            assert_eq!(seen.lock().unwrap().len(), 1, "{} {}: the refusal was sent again", status, reason);
            let q = crate::cloud::quota_info().unwrap();
            assert_eq!((q.state.as_str(), q.reason.as_str()), ("stopped", reason));
            // the cause is fixed: the next turn goes through
            let second = ask(&gateway_model());
            std::env::remove_var("LAERTES_API_KEY");
            assert_eq!(second.unwrap(), "back again");
            assert_eq!(seen.lock().unwrap().len(), 2);
        }
    }

    #[test]
    fn a_403_policy_blocked_is_not_sent_again_and_shows_the_message_without_a_key_hint() {
        for streamed in [false, true] {
            let said = "Company policy blocks this request: rule no-customer-data.";
            let (address, seen) = fake::serve_with_headers(vec![
                (403, quota_headers("ok", None), refusal_body(said, "policy_blocked")),
                (200, quota_headers("ok", None), ok_body("unused")),
            ]);
            let _g = crate::cloud::switch_test::set(true, Some(&format!("{}/api/v1/messages", address)));
            std::env::set_var("LAERTES_API_KEY", GW_KEY);
            let err = if streamed { ask_stream(&gateway_model()) } else { ask(&gateway_model()) }.unwrap_err();
            std::env::remove_var("LAERTES_API_KEY");
            assert_eq!(err, said);
            assert_eq!(seen.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn too_many_concurrent_waits_for_retry_after_and_goes_through_on_the_second_try() {
        let busy = {
            let mut h = quota_headers("ok", Some("too_many_concurrent"));
            h.push(("Retry-After", "1".to_string()));
            h
        };
        let (address, seen) = fake::serve_with_headers(vec![
            (429, busy, refusal_body("Too many requests at once.", "too_many_concurrent")),
            (200, quota_headers("ok", None), ok_body("second try")),
        ]);
        let _g = crate::cloud::switch_test::set(true, Some(&format!("{}/api/v1/messages", address)));
        std::env::set_var("LAERTES_API_KEY", GW_KEY);
        let started = std::time::Instant::now();
        let reply = ask(&gateway_model());
        std::env::remove_var("LAERTES_API_KEY");
        assert_eq!(reply.unwrap(), "second try");
        assert!(started.elapsed() >= Duration::from_millis(900) && started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let key = |i: usize| seen[i].headers.iter().find(|h| h.starts_with("idempotency-key: ")).cloned();
        assert!(key(0).is_some() && key(0) == key(1));
    }

    #[test]
    fn with_the_switch_off_the_quota_headers_and_reasons_change_nothing() {
        // A model that is no gateway setting, an address that is no Messages API: its headers are none of the client's business.
        let said = refusal_body("rate limited", "rate_limited");
        let (address, seen) = fake::serve_with_headers(vec![
            (200, quota_headers("critical", None), ok_body("plain")),
            (402, quota_headers("stopped", Some("quota_exhausted")), said),
        ]);
        let other = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m"});
        {
            let _g = crate::cloud::switch_test::set(false, None);
            assert_eq!(ask(&other).unwrap(), "plain");
            let err = ask(&other).unwrap_err();
            assert!(err.contains("status 402") && err.contains("rate limited"), "{}", err);
            assert!(crate::cloud::quota_info().is_none());
            assert!(crate::cloud::take_notice().is_none());
            assert!(ask(&gateway_model()).unwrap_err().contains(crate::cloud::NOT_ACTIVE));
        }
        assert_eq!(seen.lock().unwrap().len(), 2);
        // The switch on, but the request goes to another address: the same.
        let (address, _seen) = fake::serve_with_headers(vec![(200, quota_headers("critical", None), ok_body("plain"))]);
        let _g = crate::cloud::switch_test::set(true, Some("http://127.0.0.1:9/api/v1/messages"));
        let other = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m"});
        assert_eq!(ask(&other).unwrap(), "plain");
        assert!(crate::cloud::quota_info().is_none());
    }

    const OWN: &str = "sk-own-SecretProviderKey-0123456789";

    #[test]
    fn the_own_provider_key_goes_out_as_a_header_only_with_the_switch_on_and_the_variable_set() {
        let (address, seen) = fake::serve_with_headers(vec![(200, quota_headers("ok", None), ok_body("a")), (200, quota_headers("ok", None), ok_body("b"))]);
        let base = format!("{}/api/v1/messages", address);
        let sent = |i: usize, name: &str| seen.lock().unwrap()[i].headers.iter().find(|h| h.starts_with(name)).cloned();
        std::env::set_var("LAERTES_API_KEY", GW_KEY);
        {
            // variable set: both headers
            let _g = crate::cloud::switch_test::set(true, Some(&base));
            std::env::set_var("LAERTES_PROVIDER_KEY", OWN);
            assert_eq!(ask(&gateway_model()).unwrap(), "a");
            std::env::remove_var("LAERTES_PROVIDER_KEY");
            assert_eq!(sent(0, "x-laertes-provider-key:"), Some(format!("x-laertes-provider-key: {}", OWN.to_lowercase())));
            assert_eq!(sent(0, "x-laertes-billing:"), Some("x-laertes-billing: own_key".to_string()));
            // variable not set: neither
            assert_eq!(ask(&gateway_model()).unwrap(), "b");
            assert_eq!((sent(1, "x-laertes-provider-key:"), sent(1, "x-laertes-billing:")), (None, None));
        }
        // switch off: the gateway request does not go out at all, so the key goes nowhere
        {
            let _g = crate::cloud::switch_test::set(false, None);
            std::env::set_var("LAERTES_PROVIDER_KEY", OWN);
            assert!(crate::cloud::provider_key().is_none());
            let err = ask(&gateway_model()).unwrap_err();
            std::env::remove_var("LAERTES_PROVIDER_KEY");
            assert!(err.contains(crate::cloud::NOT_ACTIVE) && !err.contains(OWN), "{}", err);
        }
        std::env::remove_var("LAERTES_API_KEY");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_401_byok_key_rejected_is_not_sent_again_and_the_provider_key_appears_nowhere() {
        for streamed in [false, true] {
            // the server message even echoes the key; it must not come out
            let said = format!("The provider refused your key {}.", OWN);
            let mut h = quota_headers("ok", Some("byok_key_rejected"));
            h.push(("x-laertes-billing", "own_key".to_string()));
            h.push(("x-laertes-fee", "0.042".to_string()));
            let (address, seen) = fake::serve_with_headers(vec![(401, h, refusal_body(&said, "byok_key_rejected")), (200, quota_headers("ok", None), ok_body("unused"))]);
            let _g = crate::cloud::switch_test::set(true, Some(&format!("{}/api/v1/messages", address)));
            std::env::set_var("LAERTES_API_KEY", GW_KEY);
            std::env::set_var("LAERTES_PROVIDER_KEY", OWN);
            let err = if streamed { ask_stream(&gateway_model()) } else { ask(&gateway_model()) }.unwrap_err();
            let q = crate::cloud::quota_info().unwrap();
            let status = q.status_text(1_900_000_000);
            let stored = q.to_json().to_string();
            let notice = QuotaInfoNotice::of(&q);
            std::env::remove_var("LAERTES_PROVIDER_KEY");
            std::env::remove_var("LAERTES_API_KEY");
            assert_eq!(err, "The provider refused your key [key].");
            assert_eq!(seen.lock().unwrap().len(), 1, "a rejected key is not sent again");
            assert_eq!((q.billing.as_str(), q.fee.as_str(), q.reason.as_str()), ("own_key", "0.042", "byok_key_rejected"));
            for (what, text) in [("error", &err), ("status", &status), ("stored quota", &stored), ("notice", &notice.0)] {
                assert!(!text.to_lowercase().contains(&OWN.to_lowercase()), "{} leaks the key: {}", what, text);
            }
        }
    }

    /// The notice a warn would give, so the leak scan covers it too.
    struct QuotaInfoNotice(String);
    impl QuotaInfoNotice {
        fn of(q: &crate::cloud::QuotaInfo) -> QuotaInfoNotice {
            let mut warn = q.clone();
            warn.state = "warn".to_string();
            QuotaInfoNotice(warn.notice(1_900_000_000))
        }
    }

    #[test]
    fn a_test_loop_stop_ends_the_loop_with_one_answer_without_tools() {
        std::env::set_var("PENELOPE_TEST_KEY_STOP", "test-key-stop-0123456789");
        let (address, seen) = fake::serve(vec![
            (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "edit", "arguments": "{}"}}]}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string()),
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "Tests failed three times; the parser still fails."}}],
                "usage": {"prompt_tokens": 20, "completion_tokens": 5}}).to_string()),
        ]);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "gpt-6.2-astra", "api_key_env": "PENELOPE_TEST_KEY_STOP"});
        let mut history = vec![json!({"role": "user", "content": "fix it"})];
        let tools = vec![json!({"name": "edit", "description": "", "inputSchema": {"type": "object"}})];
        let mut usage = Usage::default();
        let mut calls = 0;
        let answer = run_loop(&model, "", &mut history, &tools, 4, None, &mut usage, &mut |_| {
            calls += 1;
            (format!("{}: STOP. `cargo test` failed 3 times.", crate::tools::TEST_STOP), false)
        }, &mut |_| {}).unwrap();
        assert_eq!(answer, "Tests failed three times; the parser still fails.");
        assert_eq!(calls, 1);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].body.get("tools").is_none(), "{}", seen[1].body);
        let messages = seen[1].body["messages"].as_array().unwrap();
        let last = messages.iter().rev().find(|m| m["role"] == "tool").unwrap();
        let result = last["content"].as_str().unwrap();
        assert!(result.contains(crate::tools::TEST_STOP) && result.contains("Write the final answer"), "{}", result);
    }

    #[test]
    fn effort_reaches_the_anthropic_and_the_openai_body() {
        std::env::set_var("PENELOPE_TEST_KEY_EFFORT", "test-key-effort-0123456789");
        let (address, seen) = fake::serve(vec![
            (200, json!({"content": [{"type": "text", "text": "a"}], "stop_reason": "end_turn"}).to_string()),
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "b"}}]}).to_string()),
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "c"}}]}).to_string()),
        ]);
        let history = vec![json!({"role": "user", "content": "hello"})];
        let anthropic = json!({"kind": "anthropic", "base_url": address, "model": "claude-opus-5-5",
                               "api_key_env": "PENELOPE_TEST_KEY_EFFORT", "effort": "medium"});
        chat(&anthropic, "", &history, &[]).unwrap();
        let openai = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "gpt-6.2-astra",
                            "api_key_env": "PENELOPE_TEST_KEY_EFFORT"});
        chat(&openai, "", &history, &[]).unwrap();
        let openai_high = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "gpt-6.2-astra",
                                 "api_key_env": "PENELOPE_TEST_KEY_EFFORT", "effort": "max"});
        chat(&openai_high, "", &history, &[]).unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(seen[0].body["output_config"], json!({"effort": "medium"}));
        assert_eq!(seen[1].body["reasoning_effort"], json!("high"));
        assert_eq!(seen[2].body["reasoning_effort"], json!("max"));
        assert!(seen.iter().all(|s| !s.body.to_string().contains("test-key-effort")));
    }

    #[test]
    fn openai_reply_captures_prompt_cache_hit_tokens_and_scales_cache_rate_by_provider() {
        let (address, _) = fake::serve(vec![
            (200, json!({
                "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1000, "completion_tokens": 10, "prompt_cache_hit_tokens": 800}
            }).to_string()),
        ]);
        let ds = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "deepseek-v4.1-flash", "api_key_env": ""});
        let reply = chat(&ds, "", &[user_message("hi")], &[]).unwrap();
        assert_eq!(reply.cache_read_in, 800);
        assert_eq!(reply.cached, 800);

        let ds_usage = Usage { tokens_in: 1000, cache_read_in: 800, cache_read_half: model_uses_half_cache_rate(&ds), ..Default::default() };
        assert_eq!(ds_usage.billed_in(), 280); // 200 uncached + 800 * 0.1

        let oai = json!({"kind": "openai", "base_url": "https://api.openai.com/v1", "model": "gpt-4o"});
        let oai_usage = Usage { tokens_in: 1000, cache_read_in: 800, cache_read_half: model_uses_half_cache_rate(&oai), ..Default::default() };
        assert_eq!(oai_usage.billed_in(), 600); // 200 uncached + 800 * 0.5
    }

    fn call_reply(id: &str, args: &str) -> (u16, String) {
        (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "",
            "tool_calls": [{"id": id, "type": "function", "function": {"name": "run", "arguments": args}}]}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).to_string())
    }

    fn loop_requests(calls: [&str; 3]) -> String {
        std::env::set_var("PENELOPE_TEST_KEY_SISYPHUS", "test-key-sisyphus-0123456789");
        let done = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).to_string();
        let (address, seen) = fake::serve(vec![call_reply("a", calls[0]), call_reply("b", calls[1]), call_reply("c", calls[2]), (200, done)]);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m", "api_key_env": "PENELOPE_TEST_KEY_SISYPHUS"});
        let mut history = vec![user_message("start task")];
        let mut usage = Usage::default();
        run_loop(&model, "", &mut history, &[], 8, None, &mut usage, &mut |_| ("same output".to_string(), true), &mut |_| {}).unwrap();
        let last = seen.lock().unwrap().last().unwrap().body.to_string();
        last
    }

    #[test]
    fn the_tool_loop_tells_a_model_that_repeats_one_call_with_one_result() {
        let sent = loop_requests([r#"{"command":"ls"}"#; 3]);
        assert!(sent.contains("SISYPHUS"), "{}", sent);
    }

    #[test]
    fn the_tool_loop_stays_quiet_for_different_commands() {
        let sent = loop_requests([r#"{"command":"ls"}"#, r#"{"command":"pwd"}"#, r#"{"command":"date"}"#]);
        assert!(!sent.contains("SISYPHUS"), "{}", sent);
    }

    /// How many calls of a turn with one tool call ran while this message of the person was waiting.
    fn calls_run_while_waiting(message: &str) -> (usize, String) {
        std::env::set_var("PENELOPE_TEST_KEY_URGENT", "test-key-urgent-0123456789");
        let done = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).to_string();
        let (address, seen) = fake::serve(vec![call_reply("a", r#"{"command":"ls"}"#), (200, done.clone()), (200, done)]);
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "m", "api_key_env": "PENELOPE_TEST_KEY_URGENT"});
        let queue = std::sync::Arc::new(std::sync::Mutex::new(vec![message.to_string()]));
        let mut history = vec![user_message("start task")];
        let mut usage = Usage::default();
        let mut ran = 0;
        crate::livesteer::with_queue(&queue, || {
            run_loop_stream_steered(&model, "", &mut history, &[], 8, None, &mut usage, &mut |_| None, &mut || None,
                                    &mut |_| { ran += 1; ("listing".to_string(), true) }, &mut |_| {}, None,
                                    &mut || std::mem::take(&mut *queue.lock().unwrap()), &mut |_| {}).unwrap();
        });
        let second = seen.lock().unwrap()[1].body.to_string();
        (ran, second)
    }

    #[test]
    fn a_message_with_an_exclamation_mark_stops_the_calls_that_have_not_run() {
        let (ran, sent) = calls_run_while_waiting("!stop, wrong folder");
        assert_eq!(ran, 0);
        assert!(sent.contains("NOT run") && sent.contains("wrong folder"), "{}", sent);
    }

    #[test]
    fn a_message_without_an_exclamation_mark_waits_for_the_tools() {
        let (ran, sent) = calls_run_while_waiting("also check the tests");
        assert_eq!(ran, 1);
        assert!(sent.contains("listing") && sent.contains("check the tests"), "{}", sent);
    }

    #[test]
    fn only_openai_gets_a_cache_key_and_it_follows_the_stable_prefix() {
        let openai = json!({"kind": "openai", "base_url": "https://api.openai.com/v1", "model": "gpt-x"});
        let tools = vec![json!({"name": "read", "description": "d", "inputSchema": {"type": "object"}})];
        let a = cache_key(&openai, &format!("stable{}turn 1", DYNAMIC_SPLIT), &tools).unwrap();
        let b = cache_key(&openai, &format!("stable{}turn 2", DYNAMIC_SPLIT), &tools).unwrap();
        assert_eq!(a, b, "the dynamic part does not move the key");
        assert_ne!(a, cache_key(&openai, "other", &tools).unwrap());
        for base in ["http://localhost:11434/v1", "https://api.deepseek.com/v1"] {
            assert_eq!(cache_key(&json!({"kind": "openai", "base_url": base}), "stable", &tools), None, "{}", base);
        }
        assert_eq!(cache_key(&json!({"kind": "openai"}), "stable", &tools), None, "no base url is a local model");
    }
}

/// A small HTTP server for tests. It plays an endpoint: every request gets the next prepared body, and the server
/// keeps what it received. No test talks to a real provider.
#[cfg(any(test, feature = "test-fake"))]
pub mod fake {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    pub struct Seen {
        pub path: String,
        /// Header lines in lower case.
        pub headers: Vec<String>,
        pub body: serde_json::Value,
    }

    /// Starts the server on a free port. Returns its address and the list of received requests.
    pub fn serve(replies: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<Seen>>>) {
        serve_with_headers(replies.into_iter().map(|(status, body)| (status, Vec::new(), body)).collect())
    }

    /// Like `serve`, with response headers (name, value) per reply.
    pub fn serve_with_headers(replies: Vec<(u16, Vec<(&'static str, String)>, String)>) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for (status, extra, reply) in replies {
                let Ok((stream, _)) = listener.accept() else { return };
                let mut reader = BufReader::new(stream);
                let (mut first, mut headers, mut length) = (String::new(), Vec::new(), 0usize);
                let _ = reader.read_line(&mut first);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    let line = line.trim().to_lowercase();
                    if let Some(n) = line.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap_or(0);
                    }
                    headers.push(line);
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                log.lock().unwrap().push(Seen { path: first.split_whitespace().nth(1).unwrap_or("").to_string(), headers,
                                                body: serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null) });
                let mut stream = reader.into_inner();
                let more: String = extra.iter().map(|(n, v)| format!("{}: {}\r\n", n, v)).collect();
                let _ = write!(stream, "HTTP/1.1 {} X\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}", status, more, reply.len(), reply);
                let _ = stream.flush();
            }
        });
        (address, seen)
    }

    /// Like `serve`, but every answer is a server-sent event stream: a list of (delay in milliseconds before the chunk,
    /// chunk text). The response has no length and ends when the list does, so a list that stops early plays a cut
    /// connection. A reply with the status 200 and the type `application/json` is a server that ignores `stream`.
    pub fn serve_stream(replies: Vec<(u16, &'static str, Vec<(u64, String)>)>) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for (status, content_type, chunks) in replies {
                let Ok((stream, _)) = listener.accept() else { return };
                let mut reader = BufReader::new(stream);
                let (mut first, mut headers, mut length) = (String::new(), Vec::new(), 0usize);
                let _ = reader.read_line(&mut first);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    let line = line.trim().to_lowercase();
                    if let Some(n) = line.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap_or(0);
                    }
                    headers.push(line);
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                log.lock().unwrap().push(Seen { path: first.split_whitespace().nth(1).unwrap_or("").to_string(), headers,
                                                body: serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null) });
                let mut stream = reader.into_inner();
                let _ = write!(stream, "HTTP/1.1 {} X\r\nContent-Type: {}\r\nConnection: close\r\n\r\n", status, content_type);
                let _ = stream.flush();
                for (delay, chunk) in chunks {
                    if delay > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(delay));
                    }
                    if write!(stream, "{}", chunk).is_err() || stream.flush().is_err() {
                        break;
                    }
                }
            }
        });
        (address, seen)
    }

    /// Like `serve`, but every answer waits its own delay in milliseconds before it is written, and each connection
    /// has its own thread. Tests use it for a model call that sleeps and for parts that must overlap.
    pub fn serve_parallel(replies: Vec<(u16, String, u64)>) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let queue = Arc::new(Mutex::new(replies));
        std::thread::spawn(move || {
            let mut handlers = Vec::new();
            loop {
                let Ok((stream, _)) = listener.accept() else { return };
                let job = queue.clone();
                let log = log.clone();
                handlers.push(std::thread::spawn(move || {
                    let (status, reply, delay) = {
                        let mut queue = job.lock().unwrap();
                        if queue.is_empty() { return; }
                        queue.remove(0)
                    };
                    let mut reader = BufReader::new(stream);
                    let (mut first, mut headers, mut length) = (String::new(), Vec::new(), 0usize);
                    let _ = reader.read_line(&mut first);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                            break;
                        }
                        let line = line.trim().to_lowercase();
                        if let Some(n) = line.strip_prefix("content-length:") {
                            length = n.trim().parse().unwrap_or(0);
                        }
                        headers.push(line);
                    }
                    let mut body = vec![0u8; length];
                    let _ = reader.read_exact(&mut body);
                    log.lock().unwrap().push(Seen { path: first.split_whitespace().nth(1).unwrap_or("").to_string(), headers,
                                                    body: serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null) });
                    if delay > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(delay));
                    }
                    let mut stream = reader.into_inner();
                    let _ = write!(stream, "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, reply.len(), reply);
                    let _ = stream.flush();
                }));
                if queue.lock().unwrap().is_empty() {
                    break;
                }
            }
            for handler in handlers {
                let _ = handler.join();
            }
        });
        (address, seen)
    }

}
