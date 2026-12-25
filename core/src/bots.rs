//! A two-way chat bot for Telegram and Slack, inside the core.
//!
//! Telegram uses long polling (`getUpdates`), Slack uses Socket Mode (a websocket the bot opens itself), so no public
//! server is needed for either. One `Hub` serves one transport: it pairs chats, runs the turns of a paired chat on
//! the normal chat engine (`backend::Chat`, `agentchat`), shows progress as one edited message, splits long answers,
//! and turns questions and approvals of the agent into buttons.
//!
//! Rules that hold for every message:
//! - Tokens come from the environment or the credential store (`auth`), never from `config.json`. Every text that
//!   leaves this module (log, error, reply) passes `redact`; a Telegram URL holds the token.
//! - Only paired chats are served. Pairing needs the one-time code from the terminal: 5 tries, 10 minutes. An unknown
//!   sender gets no answer and is logged once.
//! - A bot turn runs on the permissions of a normal session. The text of a message is plain text for the model: no
//!   `@file` expansion, no slash command of a plugin, no settings command. An answer to an approval comes only from a
//!   button in the paired chat that the question was sent to, bound to the request id; the agent cannot answer for
//!   itself, and the answer "always" (which writes the settings) is not offered.

use crate::backend::{Chat, Event};
use crate::config::Ctx;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const PAIR_TRIES: u64 = 5;
pub const PAIR_TTL_SECS: u64 = 600;
/// A reply is split into messages of at most this many characters.
pub const MSG_LIMIT: usize = 4000;
/// A progress message is edited at most once in this time.
pub const EDIT_GAP: Duration = Duration::from_secs(2);
const DEFAULT_MAX_FILE_MB: u64 = 10;

// ---------------------------------------------------------------------------------------------------------------------
// Secrets never leave this module as text.
// ---------------------------------------------------------------------------------------------------------------------

fn secret_patterns() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\d{6,12}:[A-Za-z0-9_-]{30,}|xox[a-z]-[A-Za-z0-9-]{10,}|xapp-[A-Za-z0-9-]{10,}").unwrap())
}

/// Replaces every token shape and every exact secret in `text` with `***`.
pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = secret_patterns().replace_all(text, "***").to_string();
    for s in secrets.iter().filter(|s| s.len() >= 8) {
        out = out.replace(s.as_str(), "***");
    }
    out
}

/// The token of a bot: the environment variable named in `bots.KIND.token_env` (or the default name), else the
/// credential store. `slot` is `bot` or `app` (Slack has both).
pub fn token(ctx: &Ctx, kind: &str, slot: &str) -> Option<(String, &'static str)> {
    let default_env = match (kind, slot) {
        ("telegram", _) => "PENELOPE_TELEGRAM_TOKEN",
        ("slack", "app") => "PENELOPE_SLACK_APP_TOKEN",
        _ => "PENELOPE_SLACK_BOT_TOKEN",
    };
    let key = if slot == "app" { "app_token_env" } else { "token_env" };
    let env_name = ctx.cfg["bots"][kind][key].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(default_env).to_string();
    if let Some(v) = std::env::var(&env_name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
        return Some((v, "environment"));
    }
    let store = if kind == "telegram" { "telegram-bot".to_string() } else { format!("slack-{}", slot) };
    Some(crate::auth::get(&store)).filter(|v| !v.is_empty()).map(|v| (v, "credential store"))
}

// ---------------------------------------------------------------------------------------------------------------------
// Text: splitting and formatting.
// ---------------------------------------------------------------------------------------------------------------------

/// Splits text into chunks of at most `limit` characters, at paragraph, line or word borders. A code fence that a cut
/// opens in the middle is closed at the end of the chunk and opened again in the next one.
pub fn split_text(text: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text.trim_end().to_string();
    let mut reopen = false;
    while !rest.is_empty() {
        let prefix = if reopen { "```\n" } else { "" };
        let room = limit.saturating_sub(prefix.chars().count() + 4);
        if prefix.chars().count() + rest.chars().count() <= limit {
            out.push(format!("{}{}", prefix, rest));
            break;
        }
        let chars: Vec<char> = rest.chars().collect();
        let window: String = chars[..room.min(chars.len())].iter().collect();
        let cut_bytes = ["\n\n", "\n", " "].iter().find_map(|sep| window.rfind(sep).filter(|i| *i > window.len() / 3).map(|i| i + sep.len())).unwrap_or(window.len());
        let (head, tail) = rest.split_at(cut_bytes);
        let mut chunk = format!("{}{}", prefix, head.trim_end());
        let open = chunk.matches("```").count() % 2 == 1;
        if open {
            chunk.push_str("\n```");
        }
        out.push(chunk);
        reopen = open;
        rest = tail.trim_start_matches('\n').to_string();
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn esc_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Runs `f` over the text outside inline code and code fences and writes code through `code`.
fn map_segments(text: &str, plain: &dyn Fn(&str) -> String, code: &dyn Fn(&str, bool) -> String) -> String {
    let mut out = String::new();
    let mut in_fence = false;
    let mut fence = String::new();
    let mut prose = String::new();
    let flush = |prose: &mut String, out: &mut String| {
        if prose.is_empty() {
            return;
        }
        static INLINE: OnceLock<regex::Regex> = OnceLock::new();
        let re = INLINE.get_or_init(|| regex::Regex::new(r"`([^`\n]+)`").unwrap());
        let mut last = 0;
        for m in re.captures_iter(prose) {
            let whole = m.get(0).unwrap();
            out.push_str(&plain(&prose[last..whole.start()]));
            out.push_str(&code(&m[1], false));
            last = whole.end();
        }
        out.push_str(&plain(&prose[last..]));
        prose.clear();
    };
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            if in_fence {
                out.push_str(&code(fence.trim_end_matches('\n'), true));
                out.push('\n');
                fence.clear();
                in_fence = false;
            } else {
                flush(&mut prose, &mut out);
                in_fence = true;
            }
            continue;
        }
        if in_fence { fence.push_str(line) } else { prose.push_str(line) }
    }
    if in_fence {
        out.push_str(&code(fence.trim_end_matches('\n'), true));
    }
    flush(&mut prose, &mut out);
    out
}

/// Markdown of the model as Telegram HTML: bold, inline code, code blocks, headings, links.
pub fn telegram_html(text: &str) -> String {
    static BOLD: OnceLock<regex::Regex> = OnceLock::new();
    static HEAD: OnceLock<regex::Regex> = OnceLock::new();
    static LINK: OnceLock<regex::Regex> = OnceLock::new();
    let bold = BOLD.get_or_init(|| regex::Regex::new(r"\*\*([^*\n]+)\*\*").unwrap());
    let head = HEAD.get_or_init(|| regex::Regex::new(r"(?m)^#{1,6}\s+(.+)$").unwrap());
    let link = LINK.get_or_init(|| regex::Regex::new(r#"\[([^\]\n]+)\]\((https?://[^)\s"]+)\)"#).unwrap());
    map_segments(
        text,
        &|s| {
            let s = esc_html(s);
            let s = head.replace_all(&s, "<b>$1</b>").to_string();
            let s = bold.replace_all(&s, "<b>$1</b>").to_string();
            link.replace_all(&s, "<a href=\"$2\">$1</a>").to_string()
        },
        &|c, block| if block { format!("<pre>{}</pre>", esc_html(c)) } else { format!("<code>{}</code>", esc_html(c)) },
    )
}

/// Markdown of the model as Slack mrkdwn: `*bold*`, code, links as `<url|text>`.
pub fn slack_mrkdwn(text: &str) -> String {
    static BOLD: OnceLock<regex::Regex> = OnceLock::new();
    static HEAD: OnceLock<regex::Regex> = OnceLock::new();
    static LINK: OnceLock<regex::Regex> = OnceLock::new();
    let bold = BOLD.get_or_init(|| regex::Regex::new(r"\*\*([^*\n]+)\*\*").unwrap());
    let head = HEAD.get_or_init(|| regex::Regex::new(r"(?m)^#{1,6}\s+(.+)$").unwrap());
    let link = LINK.get_or_init(|| regex::Regex::new(r#"\[([^\]\n]+)\]\((https?://[^)\s"]+)\)"#).unwrap());
    map_segments(
        text,
        &|s| {
            let s = esc_html(s);
            let s = head.replace_all(&s, "*$1*").to_string();
            let s = bold.replace_all(&s, "*$1*").to_string();
            link.replace_all(&s, "<$2|$1>").to_string()
        },
        &|c, block| if block { format!("```\n{}\n```", esc_html(c)) } else { format!("`{}`", esc_html(c)) },
    )
}

// ---------------------------------------------------------------------------------------------------------------------
// HTTP with retries.
// ---------------------------------------------------------------------------------------------------------------------

#[derive(Debug)]
pub struct ApiErr {
    pub status: u16,
    pub retry_after: Option<u64>,
    pub text: String,
}

pub enum Body {
    Json(Value),
    Form(Vec<(String, String)>),
    Bytes { content_type: String, data: Vec<u8> },
}

/// One HTTP client with the retry rules: 429 waits for `retry_after` (at most 120 s), network errors and 5xx back off
/// 1, 2, 4 s (`bots.backoff_ms` changes the first step), at most 5 tries.
pub struct Api {
    agent: ureq::Agent,
    backoff_ms: u64,
    secrets: Vec<String>,
    pub sleeps: Mutex<Vec<u64>>,
}

impl Api {
    pub fn new(ctx: &Ctx, secrets: Vec<String>, timeout: u64) -> Api {
        Api { agent: crate::net::agent(timeout), backoff_ms: ctx.cfg["bots"]["backoff_ms"].as_u64().unwrap_or(1000), secrets, sleeps: Mutex::new(Vec::new()) }
    }

    fn pause(&self, ms: u64) {
        self.sleeps.lock().unwrap_or_else(|e| e.into_inner()).push(ms);
        std::thread::sleep(Duration::from_millis(ms));
    }

    fn once(&self, url: &str, headers: &[(String, String)], body: &Body) -> Result<Value, ApiErr> {
        let mut req = self.agent.post(url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let result = match body {
            Body::Json(v) => req.send_json(v.clone()),
            Body::Form(f) => req.send_form(&f.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect::<Vec<_>>()),
            Body::Bytes { content_type, data } => req.set("Content-Type", content_type).send_bytes(data),
        };
        match result {
            Ok(resp) => {
                let text = resp.into_string().unwrap_or_default();
                Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({"ok": true, "raw": text})))
            }
            Err(ureq::Error::Status(code, resp)) => {
                let header_wait = resp.header("Retry-After").and_then(|v| v.trim().parse::<u64>().ok());
                let text = resp.into_string().unwrap_or_default();
                let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                let retry_after = v["parameters"]["retry_after"].as_u64().or(header_wait);
                let said = v["description"].as_str().or(v["error"].as_str()).unwrap_or(&text).chars().take(300).collect::<String>();
                Err(ApiErr { status: code, retry_after, text: redact(&said, &self.secrets) })
            }
            Err(ureq::Error::Transport(t)) => Err(ApiErr { status: 0, retry_after: None, text: redact(&t.to_string(), &self.secrets) }),
        }
    }

    pub fn post(&self, url: &str, headers: &[(String, String)], body: &Body) -> Result<Value, ApiErr> {
        let mut attempt = 0u32;
        loop {
            match self.once(url, headers, body) {
                Ok(v) => return Ok(v),
                Err(e) if attempt < 4 && (e.status == 429 || e.status == 0 || e.status >= 500) => {
                    let wait_ms = if e.status == 429 { e.retry_after.unwrap_or(1).min(120) * 1000 } else { self.backoff_ms << attempt };
                    self.pause(wait_ms);
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The transport trait and the events a transport delivers.
// ---------------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Button {
    pub label: String,
    pub data: String,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct FileRef {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Inbound {
    Message { chat: String, user: String, name: String, text: String, files: Vec<FileRef> },
    Button { chat: String, user: String, data: String, id: String },
}

pub trait Transport: Send + Sync {
    fn kind(&self) -> &'static str;
    /// Sends one message. The text is Markdown; the transport formats it and retries as plain text when the formatting
    /// is refused. Returns the id of the message.
    fn send(&self, chat: &str, text: &str, buttons: &[Button]) -> Result<String, String>;
    /// Replaces the text of a message and removes its buttons.
    fn edit(&self, chat: &str, msg: &str, text: &str) -> Result<(), String>;
    fn send_file(&self, chat: &str, name: &str, data: &[u8], caption: &str) -> Result<(), String>;
    fn download(&self, f: &FileRef) -> Result<Vec<u8>, String>;
    /// Tells the platform that a button press arrived (Telegram shows a spinner until then).
    fn ack_button(&self, id: &str, text: &str) -> Result<(), String>;
}

// ---------------------------------------------------------------------------------------------------------------------
// Telegram.
// ---------------------------------------------------------------------------------------------------------------------

pub struct Telegram {
    base: String,
    token: String,
    pub api: Api,
}

impl Telegram {
    pub fn new(ctx: &Ctx, token: String) -> Telegram {
        let base = ctx.cfg["bots"]["telegram"]["api_base"].as_str().filter(|s| !s.is_empty()).map(String::from)
            .or_else(|| std::env::var("PENELOPE_TELEGRAM_API").ok().filter(|s| !s.is_empty())).unwrap_or_else(|| "https://api.telegram.org".to_string());
        Telegram { api: Api::new(ctx, vec![token.clone()], 75), base: base.trim_end_matches('/').to_string(), token }
    }

    fn call(&self, method: &str, body: Value) -> Result<Value, String> {
        let url = format!("{}/bot{}/{}", self.base, self.token, method);
        let v = self.api.post(&url, &[], &Body::Json(body)).map_err(|e| format!("telegram {}: {}{}", method, if e.status > 0 { format!("{} ", e.status) } else { String::new() }, e.text))?;
        if v["ok"].as_bool() == Some(false) {
            return Err(format!("telegram {}: {}", method, redact(v["description"].as_str().unwrap_or("refused"), &[self.token.clone()])));
        }
        Ok(v)
    }

    pub fn get_me(&self) -> Result<String, String> {
        let v = self.call("getMe", json!({}))?;
        Ok(v["result"]["username"].as_str().unwrap_or("").to_string())
    }

    pub fn get_updates(&self, offset: i64, wait: u64) -> Result<Vec<Value>, String> {
        let v = self.call("getUpdates", json!({"offset": offset, "timeout": wait, "allowed_updates": ["message", "callback_query"]}))?;
        Ok(v["result"].as_array().cloned().unwrap_or_default())
    }

    pub fn set_commands(&self) {
        let list: Vec<Value> = [("help", "what I can do"), ("status", "state of this chat"), ("stop", "stop the running turn"), ("new", "start a new session"),
                                ("sessions", "recent sessions"), ("blob", "talk to a named blob")]
            .iter().map(|(c, d)| json!({"command": c, "description": d})).collect();
        let _ = self.call("setMyCommands", json!({"commands": list}));
    }

    fn markup(buttons: &[Button]) -> Value {
        let rows: Vec<Value> = buttons.chunks(2).map(|row| json!(row.iter().map(|b| json!({"text": b.label.chars().take(60).collect::<String>(), "callback_data": b.data})).collect::<Vec<_>>())).collect();
        json!({"inline_keyboard": rows})
    }

    fn parse_failed(e: &str) -> bool {
        let l = e.to_lowercase();
        l.contains("parse") || l.contains("entities") || l.contains("too long")
    }
}

/// An update of Telegram as an event. Only private chats count: a group is never served.
pub fn telegram_inbound(update: &Value) -> Option<Inbound> {
    if let Some(m) = update.get("message").filter(|m| m.is_object()) {
        if m["chat"]["type"].as_str() != Some("private") {
            return None;
        }
        let chat = m["chat"]["id"].as_i64()?.to_string();
        let user = m["from"]["id"].as_i64().map(|i| i.to_string()).unwrap_or_else(|| chat.clone());
        let name = m["from"]["username"].as_str().or(m["from"]["first_name"].as_str()).unwrap_or("").to_string();
        let text = m["text"].as_str().or(m["caption"].as_str()).unwrap_or("").to_string();
        let mut files = Vec::new();
        if let Some(d) = m.get("document").filter(|d| d.is_object()) {
            files.push(FileRef { id: d["file_id"].as_str().unwrap_or("").to_string(), name: d["file_name"].as_str().unwrap_or("document").to_string(),
                                 mime: d["mime_type"].as_str().unwrap_or("application/octet-stream").to_string(), size: d["file_size"].as_u64().unwrap_or(0), url: String::new() });
        }
        if let Some(best) = m["photo"].as_array().and_then(|p| p.last()) {
            files.push(FileRef { id: best["file_id"].as_str().unwrap_or("").to_string(), name: "photo.jpg".to_string(), mime: "image/jpeg".to_string(),
                                 size: best["file_size"].as_u64().unwrap_or(0), url: String::new() });
        }
        if text.trim().is_empty() && files.is_empty() {
            return None;
        }
        return Some(Inbound::Message { chat, user, name, text, files });
    }
    if let Some(c) = update.get("callback_query").filter(|c| c.is_object()) {
        let chat = c["message"]["chat"]["id"].as_i64()?.to_string();
        let user = c["from"]["id"].as_i64()?.to_string();
        return Some(Inbound::Button { chat, user, data: c["data"].as_str()?.to_string(), id: c["id"].as_str()?.to_string() });
    }
    None
}

impl Transport for Telegram {
    fn kind(&self) -> &'static str {
        "telegram"
    }

    fn send(&self, chat: &str, text: &str, buttons: &[Button]) -> Result<String, String> {
        let html = telegram_html(text);
        let mut body = json!({"chat_id": chat, "text": if html.chars().count() <= 4096 { html.clone() } else { text.to_string() }, "disable_web_page_preview": true});
        let formatted = html.chars().count() <= 4096;
        if formatted {
            body["parse_mode"] = json!("HTML");
        }
        if !buttons.is_empty() {
            body["reply_markup"] = Telegram::markup(buttons);
        }
        let v = match self.call("sendMessage", body.clone()) {
            Err(e) if formatted && Telegram::parse_failed(&e) => {
                body["text"] = json!(text);
                body.as_object_mut().map(|o| o.remove("parse_mode"));
                self.call("sendMessage", body)?
            }
            other => other?,
        };
        Ok(v["result"]["message_id"].as_i64().map(|i| i.to_string()).unwrap_or_default())
    }

    fn edit(&self, chat: &str, msg: &str, text: &str) -> Result<(), String> {
        let message_id = msg.parse::<i64>().map_err(|_| "bad message id".to_string())?;
        let html = telegram_html(text);
        let body = json!({"chat_id": chat, "message_id": message_id, "text": html, "parse_mode": "HTML", "disable_web_page_preview": true});
        match self.call("editMessageText", body) {
            Err(e) if Telegram::parse_failed(&e) => self.call("editMessageText", json!({"chat_id": chat, "message_id": message_id, "text": text})).map(|_| ()),
            Err(e) if e.contains("not modified") => Ok(()),
            other => other.map(|_| ()),
        }
    }

    fn send_file(&self, chat: &str, name: &str, data: &[u8], caption: &str) -> Result<(), String> {
        let boundary = format!("penelope{}", crate::ask::now_secs());
        let mut body: Vec<u8> = Vec::new();
        for (k, v) in [("chat_id", chat), ("caption", caption)] {
            body.extend(format!("--{}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n", boundary, k, v).into_bytes());
        }
        let safe: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).collect();
        body.extend(format!("--{}\r\nContent-Disposition: form-data; name=\"document\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n", boundary, safe).into_bytes());
        body.extend(data);
        body.extend(format!("\r\n--{}--\r\n", boundary).into_bytes());
        let url = format!("{}/bot{}/sendDocument", self.base, self.token);
        let v = self.api.post(&url, &[], &Body::Bytes { content_type: format!("multipart/form-data; boundary={}", boundary), data: body })
            .map_err(|e| format!("telegram sendDocument: {}", e.text))?;
        if v["ok"].as_bool() == Some(false) {
            return Err(format!("telegram sendDocument: {}", redact(v["description"].as_str().unwrap_or("refused"), &[self.token.clone()])));
        }
        Ok(())
    }

    fn download(&self, f: &FileRef) -> Result<Vec<u8>, String> {
        let v = self.call("getFile", json!({"file_id": f.id}))?;
        let path = v["result"]["file_path"].as_str().ok_or("telegram gave no file path")?;
        let url = format!("{}/file/bot{}/{}", self.base, self.token, path);
        let resp = crate::net::agent(60).get(&url).call().map_err(|e| format!("telegram download: {}", redact(&e.to_string(), &[self.token.clone()])))?;
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut resp.into_reader().take(60 * 1024 * 1024), &mut data).map_err(|e| e.to_string())?;
        Ok(data)
    }

    fn ack_button(&self, id: &str, text: &str) -> Result<(), String> {
        self.call("answerCallbackQuery", json!({"callback_query_id": id, "text": text.chars().take(190).collect::<String>()})).map(|_| ())
    }
}

use std::io::Read as _;

// ---------------------------------------------------------------------------------------------------------------------
// Slack.
// ---------------------------------------------------------------------------------------------------------------------

pub struct Slack {
    base: String,
    bot: String,
    pub api: Api,
}

impl Slack {
    pub fn new(ctx: &Ctx, bot: String, app: Option<String>) -> Slack {
        let base = ctx.cfg["bots"]["slack"]["api_base"].as_str().filter(|s| !s.is_empty()).map(String::from)
            .or_else(|| std::env::var("PENELOPE_SLACK_API").ok().filter(|s| !s.is_empty())).unwrap_or_else(|| "https://slack.com/api".to_string());
        let mut secrets = vec![bot.clone()];
        secrets.extend(app);
        Slack { api: Api::new(ctx, secrets, 40), base: base.trim_end_matches('/').to_string(), bot }
    }

    fn call(&self, method: &str, body: Value) -> Result<Value, String> {
        self.call_with(method, &self.bot, Body::Json(body))
    }

    fn call_with(&self, method: &str, token: &str, body: Body) -> Result<Value, String> {
        let url = format!("{}/{}", self.base, method);
        let headers = vec![("Authorization".to_string(), format!("Bearer {}", token))];
        let v = self.api.post(&url, &headers, &body).map_err(|e| format!("slack {}: {}{}", method, if e.status > 0 { format!("{} ", e.status) } else { String::new() }, e.text))?;
        if v["ok"].as_bool() == Some(false) {
            return Err(format!("slack {}: {}", method, redact(v["error"].as_str().unwrap_or("refused"), &self.api.secrets)));
        }
        Ok(v)
    }

    pub fn auth_test(&self) -> Result<String, String> {
        let v = self.call("auth.test", json!({}))?;
        Ok(v["user"].as_str().unwrap_or("").to_string())
    }

    /// The websocket address of Socket Mode (valid for one connection, minutes).
    pub fn open_socket(&self, app_token: &str) -> Result<String, String> {
        let v = self.call_with("apps.connections.open", app_token, Body::Form(Vec::new()))?;
        v["url"].as_str().map(String::from).ok_or_else(|| "slack gave no socket address".to_string())
    }

    fn blocks(text: &str, buttons: &[Button]) -> Value {
        let mut blocks = vec![json!({"type": "section", "text": {"type": "mrkdwn", "text": text}})];
        if !buttons.is_empty() {
            // Slack takes at most 25 elements in one block.
            for row in buttons.chunks(25).take(4) {
                let elements: Vec<Value> = row.iter().map(|b| json!({"type": "button", "text": {"type": "plain_text", "text": b.label.chars().take(70).collect::<String>()}, "action_id": b.data, "value": b.data})).collect();
                blocks.push(json!({"type": "actions", "elements": elements}));
            }
        }
        json!(blocks)
    }
}

/// An envelope of Socket Mode as an event. Messages of bots, edits and other subtypes are dropped; only direct
/// messages count.
pub fn slack_inbound(payload: &Value) -> Option<Inbound> {
    match payload["type"].as_str()? {
        "event_callback" => {
            let e = &payload["event"];
            if e["type"].as_str() != Some("message") || e.get("bot_id").is_some() || e["subtype"].as_str().map(|s| s != "file_share").unwrap_or(false) {
                return None;
            }
            if e["channel_type"].as_str() != Some("im") {
                return None;
            }
            let files: Vec<FileRef> = e["files"].as_array().map(|a| a.iter().map(|f| FileRef {
                id: f["id"].as_str().unwrap_or("").to_string(), name: f["name"].as_str().unwrap_or("file").to_string(), mime: f["mimetype"].as_str().unwrap_or("application/octet-stream").to_string(),
                size: f["size"].as_u64().unwrap_or(0), url: f["url_private"].as_str().unwrap_or("").to_string() }).collect()).unwrap_or_default();
            let text = e["text"].as_str().unwrap_or("").to_string();
            if text.trim().is_empty() && files.is_empty() {
                return None;
            }
            Some(Inbound::Message { chat: e["channel"].as_str()?.to_string(), user: e["user"].as_str()?.to_string(), name: e["user"].as_str().unwrap_or("").to_string(), text, files })
        }
        "block_actions" => {
            let a = payload["actions"].as_array()?.first()?;
            Some(Inbound::Button { chat: payload["channel"]["id"].as_str().or(payload["container"]["channel_id"].as_str())?.to_string(), user: payload["user"]["id"].as_str()?.to_string(),
                                   data: a["action_id"].as_str()?.to_string(), id: payload["trigger_id"].as_str().unwrap_or("").to_string() })
        }
        _ => None,
    }
}

impl Transport for Slack {
    fn kind(&self) -> &'static str {
        "slack"
    }

    fn send(&self, chat: &str, text: &str, buttons: &[Button]) -> Result<String, String> {
        let fmt = slack_mrkdwn(text);
        let body = if buttons.is_empty() { json!({"channel": chat, "text": fmt, "mrkdwn": true}) } else { json!({"channel": chat, "text": text, "blocks": Slack::blocks(&fmt, buttons)}) };
        let v = match self.call("chat.postMessage", body) {
            Err(e) if buttons.is_empty() && (e.contains("invalid") || e.contains("400")) => self.call("chat.postMessage", json!({"channel": chat, "text": text, "mrkdwn": false}))?,
            other => other?,
        };
        Ok(v["ts"].as_str().unwrap_or("").to_string())
    }

    fn edit(&self, chat: &str, msg: &str, text: &str) -> Result<(), String> {
        self.call("chat.update", json!({"channel": chat, "ts": msg, "text": slack_mrkdwn(text), "blocks": []})).map(|_| ())
    }

    fn send_file(&self, chat: &str, name: &str, data: &[u8], caption: &str) -> Result<(), String> {
        let v = self.call_with("files.getUploadURLExternal", &self.bot, Body::Form(vec![("filename".into(), name.to_string()), ("length".into(), data.len().to_string())]))?;
        let (url, id) = (v["upload_url"].as_str().ok_or("slack gave no upload address")?.to_string(), v["file_id"].as_str().ok_or("slack gave no file id")?.to_string());
        self.api.post(&url, &[], &Body::Bytes { content_type: "application/octet-stream".to_string(), data: data.to_vec() }).map_err(|e| format!("slack upload: {}", e.text))?;
        self.call("files.completeUploadExternal", json!({"files": [{"id": id, "title": name}], "channel_id": chat, "initial_comment": caption})).map(|_| ())
    }

    fn download(&self, f: &FileRef) -> Result<Vec<u8>, String> {
        if f.url.is_empty() {
            return Err("this file has no address".to_string());
        }
        let resp = crate::net::agent(60).get(&f.url).set("Authorization", &format!("Bearer {}", self.bot)).call().map_err(|e| format!("slack download: {}", redact(&e.to_string(), &self.api.secrets)))?;
        let mut data = Vec::new();
        resp.into_reader().take(60 * 1024 * 1024).read_to_end(&mut data).map_err(|e| e.to_string())?;
        Ok(data)
    }

    fn ack_button(&self, _id: &str, _text: &str) -> Result<(), String> {
        Ok(())          // Socket Mode acknowledges the envelope itself
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The state file: offsets, pairings, sessions. It holds no token.
// ---------------------------------------------------------------------------------------------------------------------

/// The folder of the bot files: the home folder of Penelope. The paired chats belong to the token of the person; a
/// cloned project must not bring its own list. One token has one bot process, whatever folder it works in.
fn bots_dir(ctx: &Ctx) -> std::path::PathBuf {
    let dir = if cfg!(test) { ctx.root.clone() } else { crate::platform::penelope_home() };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn state_path(ctx: &Ctx) -> std::path::PathBuf {
    bots_dir(ctx).join("bots-state.json")
}

fn read_state(ctx: &Ctx) -> Value {
    std::fs::read_to_string(state_path(ctx)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}))
}

/// Reads the state, lets `f` change it, writes it back. The file is readable by its owner only.
fn update_state<T>(ctx: &Ctx, f: impl FnOnce(&mut Value) -> T) -> T {
    let dir = bots_dir(ctx);
    let _ = std::fs::create_dir_all(&dir);
    let _lock = crate::fslock::Lock::take(&dir, "bots.lock");
    let mut v = read_state(ctx);
    let out = f(&mut v);
    let _ = crate::fslock::write_atomic(&state_path(ctx), serde_json::to_string_pretty(&v).unwrap_or_default().as_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(state_path(ctx), std::fs::Permissions::from_mode(0o600));
    }
    out
}

/// A pairing code of 8 characters without look-alikes (no 0, O, 1, I), from the system's randomness.
pub fn new_code() -> String {
    const ALPHA: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let bytes = crate::mcpauth::random_bytes(8).unwrap_or_else(|_| {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(1);
        n.to_le_bytes()[..8].to_vec()
    });
    bytes.iter().map(|b| ALPHA[(*b as usize) % ALPHA.len()] as char).collect()
}

/// Starts a pairing: a new code, valid 10 minutes, 5 tries. Returns the code for the terminal.
pub fn start_pairing(ctx: &Ctx, kind: &str) -> String {
    let code = new_code();
    let expires = crate::ask::now_secs() + PAIR_TTL_SECS;
    update_state(ctx, |v| v[kind]["pairing"] = json!({"code": code, "expires": expires, "tries": 0}));
    code
}

fn eq_const(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

#[derive(Debug, PartialEq)]
pub enum Pairing {
    Paired,
    Wrong,
    /// No code is open, it expired, or the tries are used up. The sender gets no answer.
    Closed,
}

/// Checks a text against the open code of `kind` and pairs `chat` and `user` on a hit.
pub fn try_pairing(ctx: &Ctx, kind: &str, chat: &str, user: &str, name: &str, text: &str) -> Pairing {
    update_state(ctx, |v| {
        let p = v[kind]["pairing"].clone();
        let (Some(code), Some(expires)) = (p["code"].as_str().map(String::from), p["expires"].as_u64()) else { return Pairing::Closed };
        let tries = p["tries"].as_u64().unwrap_or(0);
        if crate::ask::now_secs() > expires || tries >= PAIR_TRIES {
            v[kind]["pairing"] = Value::Null;
            return Pairing::Closed;
        }
        if eq_const(&text.trim().to_uppercase(), &code) {
            let mut paired = v[kind]["paired"].as_array().cloned().unwrap_or_default();
            paired.retain(|p| p["chat"].as_str() != Some(chat));
            paired.push(json!({"chat": chat, "user": user, "name": name, "at": crate::sessions::stamp(crate::ask::now_secs())}));
            v[kind]["paired"] = json!(paired);
            v[kind]["pairing"] = Value::Null;
            return Pairing::Paired;
        }
        v[kind]["pairing"]["tries"] = json!(tries + 1);
        if tries + 1 >= PAIR_TRIES {
            v[kind]["pairing"] = Value::Null;
        }
        Pairing::Wrong
    })
}

pub fn is_paired(ctx: &Ctx, kind: &str, chat: &str, user: &str) -> bool {
    read_state(ctx)[kind]["paired"].as_array().map(|a| a.iter().any(|p| p["chat"].as_str() == Some(chat) && (p["user"].as_str() == Some(user) || p["user"].as_str().is_none()))).unwrap_or(false)
}

fn log_line(ctx: &Ctx, secrets: &[String], line: &str) {
    let line = redact(line, secrets);
    eprintln!("penelope bot: {}", line);
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(ctx.root.join("bots.log")) {
        let _ = writeln!(f, "{} {}", crate::sessions::stamp(crate::ask::now_secs()), line);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The hub: one transport, many chats.
// ---------------------------------------------------------------------------------------------------------------------

struct Slot {
    chat: Mutex<Chat>,
    cancel: Mutex<Arc<AtomicBool>>,
    busy: AtomicBool,
    blob_cancel: Mutex<Option<Arc<AtomicBool>>>,
    typed_wait: Mutex<Option<String>>,
}

struct AskRun {
    chat: String,
    req: std::path::PathBuf,
    ans: std::path::PathBuf,
    questions: Vec<crate::ask::Question>,
    answers: Vec<crate::ask::Answer>,
    cur: usize,
    picked: Vec<String>,
    msg: String,
    deadline: u64,
}

pub struct Hub {
    ctx: Ctx,
    t: Arc<dyn Transport>,
    kind: &'static str,
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    asks: Mutex<HashMap<String, AskRun>>,
    unknown: Mutex<HashSet<String>>,
    secrets: Vec<String>,
    ask_dir: std::path::PathBuf,
    stop: Arc<AtomicBool>,
}

const HELP: &str = "Penelope bot. Write a message and Penelope answers.\n/status  state of this chat\n/stop  stop the running turn\n/new  start a new session\n/sessions  recent sessions\n/resume N  go on with session N\n/blob NAME text  talk to the blob NAME\n/file PATH  send a file of the project\n/get SHA  send a stored attachment\n/help  this text\nQuestions and approvals of the agent arrive with buttons. The answer \"always\" is not offered here.";

impl Hub {
    pub fn new(ctx: &Ctx, t: Arc<dyn Transport>, secrets: Vec<String>) -> Arc<Hub> {
        let kind = t.kind();
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let ask_dir = ctx.root.join(format!("ask-bot-{}-{}-{}", kind, std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
        Arc::new(Hub { ctx: ctx.clone(), t, kind, slots: Mutex::new(HashMap::new()), asks: Mutex::new(HashMap::new()), unknown: Mutex::new(HashSet::new()), secrets, ask_dir, stop: Arc::new(AtomicBool::new(false)) })
    }

    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    fn log(&self, line: &str) {
        log_line(&self.ctx, &self.secrets, line);
    }

    fn say(&self, chat: &str, text: &str) {
        for part in split_text(text, MSG_LIMIT) {
            if let Err(e) = self.t.send(chat, &part, &[]) {
                self.log(&format!("send to {} failed: {}", chat, e));
                break;
            }
        }
    }

    fn max_file(&self) -> u64 {
        self.ctx.cfg["bots"][self.kind]["max_file_mb"].as_u64().unwrap_or(DEFAULT_MAX_FILE_MB).clamp(1, 50) * 1024 * 1024
    }

    fn slot(&self, chat: &str) -> Arc<Slot> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.entry(chat.to_string()).or_insert_with(|| {
            let stored = read_state(&self.ctx)[self.kind]["sessions"][chat].as_str().map(String::from);
            let chat_obj = match stored.and_then(|id| crate::sessions::all(&self.ctx).into_iter().find(|s| s["id"].as_str() == Some(id.as_str()))) {
                Some(entry) => Chat::resume(&self.ctx, &entry),
                None => Chat::new(),
            };
            let cancel = chat_obj.cancel.clone();
            Arc::new(Slot { chat: Mutex::new(chat_obj), cancel: Mutex::new(cancel), busy: AtomicBool::new(false), blob_cancel: Mutex::new(None), typed_wait: Mutex::new(None) })
        }).clone()
    }

    /// One event from the transport.
    pub fn handle(self: &Arc<Self>, inb: Inbound) {
        match inb {
            Inbound::Message { chat, user, name, text, files } => {
                if !is_paired(&self.ctx, self.kind, &chat, &user) {
                    self.unknown_sender(&chat, &user, &name, &text);
                    return;
                }
                self.on_message(&chat, &text, files);
            }
            Inbound::Button { chat, user, data, id } => {
                if !is_paired(&self.ctx, self.kind, &chat, &user) {
                    let _ = self.t.ack_button(&id, "not paired");
                    return;
                }
                self.on_button(&chat, &data, &id);
            }
        }
    }

    fn unknown_sender(&self, chat: &str, user: &str, name: &str, text: &str) {
        match try_pairing(&self.ctx, self.kind, chat, user, name, text) {
            Pairing::Paired => {
                self.log(&format!("{} chat {} paired", self.kind, chat));
                self.say(chat, "Paired. Write a message and Penelope answers; /help lists the commands.");
            }
            Pairing::Wrong | Pairing::Closed => {
                // No answer, so nobody learns that a bot with a pairing exists. One log line per sender.
                if self.unknown.lock().unwrap_or_else(|e| e.into_inner()).insert(format!("{}:{}", chat, user)) {
                    self.log(&format!("unknown sender on {}: user {} chat {} (not paired, no answer)", self.kind, user, chat));
                }
            }
        }
    }

    fn on_message(self: &Arc<Self>, chat: &str, text: &str, files: Vec<FileRef>) {
        let slot = self.slot(chat);
        let trimmed = text.trim();
        // A question that waits for typed text takes the next plain message.
        if !trimmed.starts_with('/') && files.is_empty() {
            let waiting = slot.typed_wait.lock().unwrap_or_else(|e| e.into_inner()).take();
            // A question that ended by a button or its time leaves the message to a normal turn.
            let open = |t: &String| self.asks.lock().unwrap_or_else(|e| e.into_inner()).contains_key(t);
            if let Some(token) = waiting.filter(open) {
                self.typed_answer(&token, chat, trimmed);
                return;
            }
        }
        if trimmed.starts_with('/') || trimmed.starts_with('!') {
            let body = &trimmed[1..];
            let (cmd, rest) = body.split_once(char::is_whitespace).map(|(c, r)| (c, r.trim())).unwrap_or((body, ""));
            let cmd = cmd.split('@').next().unwrap_or("").to_lowercase();
            if self.command(chat, &slot, &cmd, rest) {
                return;
            }
        }
        self.start_turn(chat, &slot, None, trimmed.to_string(), files);
    }

    /// True when the text was a command of the bot.
    fn command(self: &Arc<Self>, chat: &str, slot: &Arc<Slot>, cmd: &str, rest: &str) -> bool {
        match cmd {
            "start" | "help" => self.say(chat, HELP),
            "status" => {
                let paired = read_state(&self.ctx)[self.kind]["paired"].as_array().map(|a| a.len()).unwrap_or(0);
                let sess = slot.chat.try_lock().ok().and_then(|c| c.session.clone()).unwrap_or_else(|| "(running or none yet)".to_string());
                self.say(chat, &format!("{} · model {} · {} · session {} · today {:.2} EUR · paired chats {}", self.kind, self.ctx.cfg["main"]["model"].as_str().unwrap_or("-"),
                                         if slot.busy.load(Ordering::SeqCst) { "working" } else { "idle" }, sess, crate::cost::today_eur(&self.ctx), paired));
            }
            "stop" => {
                slot.cancel.lock().unwrap_or_else(|e| e.into_inner()).store(true, Ordering::SeqCst);
                if let Some(c) = slot.blob_cancel.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    c.store(true, Ordering::SeqCst);
                }
                self.close_asks_of(chat, "stopped");
                self.say(chat, if slot.busy.load(Ordering::SeqCst) { "Stopping." } else { "Nothing is running." });
            }
            "new" => {
                if slot.busy.load(Ordering::SeqCst) {
                    self.say(chat, "A turn is running. /stop first.");
                } else {
                    let fresh = Chat::new();
                    *slot.cancel.lock().unwrap_or_else(|e| e.into_inner()) = fresh.cancel.clone();
                    *slot.chat.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
                    update_state(&self.ctx, |v| { v[self.kind]["sessions"][chat] = Value::Null; });
                    self.say(chat, "New session.");
                }
            }
            "sessions" => {
                let text = crate::sessions::list(&self.ctx);
                self.say(chat, &format!("```\n{}\n```", text.lines().take(12).collect::<Vec<_>>().join("\n")));
            }
            "resume" => {
                let Ok(n) = rest.trim().parse::<usize>() else { self.say(chat, "Usage: /resume N (the number from /sessions)."); return true };
                if slot.busy.load(Ordering::SeqCst) {
                    self.say(chat, "A turn is running. /stop first.");
                    return true;
                }
                let mut all = crate::sessions::all(&self.ctx);
                all.reverse();
                match n.checked_sub(1).and_then(|i| all.get(i)) {
                    Some(entry) => {
                        let chat_obj = Chat::resume(&self.ctx, entry);
                        *slot.cancel.lock().unwrap_or_else(|e| e.into_inner()) = chat_obj.cancel.clone();
                        let title = entry["title"].as_str().unwrap_or("").to_string();
                        if let Some(id) = chat_obj.session.clone() {
                            update_state(&self.ctx, |v| { v[self.kind]["sessions"][chat] = json!(id); });
                        }
                        *slot.chat.lock().unwrap_or_else(|e| e.into_inner()) = chat_obj;
                        self.say(chat, &format!("Resumed: {}", title));
                    }
                    None => self.say(chat, "No such session."),
                }
            }
            "blob" => {
                let (name, text) = rest.split_once(char::is_whitespace).map(|(n, t)| (n.trim_start_matches('$'), t.trim())).unwrap_or((rest.trim_start_matches('$'), ""));
                if name.is_empty() || text.is_empty() {
                    self.say(chat, "Usage: /blob NAME text");
                } else {
                    self.start_turn(chat, slot, Some(name.to_string()), text.to_string(), Vec::new());
                }
            }
            "file" => self.send_project_file(chat, rest),
            "get" => self.send_attachment(chat, rest),
            _ => return false,
        }
        true
    }

    fn send_project_file(&self, chat: &str, rel: &str) {
        let project = crate::git::project_dir(&self.ctx);
        let path = project.join(rel.trim());
        let ok_path = path.canonicalize().ok().filter(|p| project.canonicalize().map(|root| p.starts_with(root)).unwrap_or(false))
            .filter(|p| !p.components().any(|c| matches!(c.as_os_str().to_str(), Some(".penelope" | ".git" | ".ssh" | ".env"))));
        let Some(path) = ok_path.filter(|p| p.is_file()) else {
            self.say(chat, "That is no file of this project (or it is a settings, secrets or git file).");
            return;
        };
        match std::fs::metadata(&path) {
            Ok(m) if m.len() > self.max_file() => self.say(chat, &format!("The file is {} KB; the limit is {} MB (bots.{}.max_file_mb).", m.len() / 1024, self.max_file() / 1024 / 1024, self.kind)),
            Ok(_) => match std::fs::read(&path) {
                Ok(data) => {
                    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".to_string());
                    if let Err(e) = self.t.send_file(chat, &name, &data, &name) {
                        self.say(chat, &format!("The file was not sent: {}", redact(&e, &self.secrets)));
                    }
                }
                Err(e) => self.say(chat, &format!("The file cannot be read: {}", e)),
            },
            Err(e) => self.say(chat, &format!("The file cannot be read: {}", e)),
        }
    }

    fn send_attachment(&self, chat: &str, sha: &str) {
        let sha = sha.trim().trim_start_matches("attachment:").trim_start_matches("penelope://attachment/");
        match crate::attach::read(&self.ctx, sha) {
            Some(data) if data.len() as u64 <= self.max_file() => {
                if let Err(e) = self.t.send_file(chat, &format!("{}.bin", sha.chars().take(12).collect::<String>()), &data, "attachment") {
                    self.say(chat, &format!("Not sent: {}", redact(&e, &self.secrets)));
                }
            }
            Some(_) => self.say(chat, "That attachment is over the file limit."),
            None => self.say(chat, "No such attachment."),
        }
    }

    /// Stores the files of a message through the attachment path and names them for the model.
    fn take_files(&self, chat: &str, files: &[FileRef]) -> String {
        let mut notes = Vec::new();
        for f in files {
            // The name comes from whoever made the file, so only plain characters of it reach the message.
            let plain = |s: &str, more: &str| s.chars().map(|c| if c.is_alphanumeric() || more.contains(c) { c } else { '_' }).take(80).collect::<String>();
            let f = &FileRef { name: plain(&f.name, "._-"), mime: plain(&f.mime, "/.+-"), ..f.clone() };
            if f.size > self.max_file() {
                self.say(chat, &format!("{} is over the limit of {} MB and was skipped.", f.name, self.max_file() / 1024 / 1024));
                continue;
            }
            match self.t.download(f).and_then(|d| if d.len() as u64 > self.max_file() { Err("over the limit".to_string()) } else { Ok(d) }) {
                Ok(data) => match crate::attach::store_bytes(&self.ctx, "bot", &f.mime, 1, &data) {
                    Ok(a) => notes.push(format!("[file {} ({}, {} bytes) stored as attachment {}; read it with attachment_read]", f.name, f.mime, data.len(), a.sha256)),
                    Err(e) => self.say(chat, &format!("{} could not be stored: {}", f.name, e)),
                },
                Err(e) => self.say(chat, &format!("{} could not be fetched: {}", f.name, redact(&e, &self.secrets))),
            }
        }
        notes.join("\n")
    }

    fn start_turn(self: &Arc<Self>, chat: &str, slot: &Arc<Slot>, blob: Option<String>, text: String, files: Vec<FileRef>) {
        if slot.busy.swap(true, Ordering::SeqCst) {
            self.say(chat, "A turn is running. /stop first, or wait for it.");
            return;
        }
        let (hub, slot, chat) = (self.clone(), slot.clone(), chat.to_string());
        std::thread::spawn(move || {
            hub.run_turn(&chat, &slot, blob, text, files);
            slot.busy.store(false, Ordering::SeqCst);
        });
    }

    fn run_turn(self: &Arc<Self>, chat: &str, slot: &Arc<Slot>, blob: Option<String>, text: String, files: Vec<FileRef>) {
        let notes = self.take_files(chat, &files);
        let message = if notes.is_empty() { text } else { format!("{}\n\n{}", text, notes) };
        if message.trim().is_empty() {
            return;
        }
        let key = format!("bot:{}:{}", self.kind, chat);
        let mut ctx = self.ctx.clone();
        ctx.cfg["_ask_person"] = json!(true);
        ctx.cfg["_acp_session"] = json!(key);
        slot.cancel.lock().unwrap_or_else(|e| e.into_inner()).store(false, Ordering::SeqCst);
        let progress = self.t.send(chat, "Working …", &[]).unwrap_or_default();
        let started = Instant::now();
        let mut lines: Vec<String> = Vec::new();
        let mut steps = 0usize;
        let mut last_edit = Instant::now();
        let hub = self.clone();
        let mut on = |event: Event| {
            if let Event::ToolStart { name, detail, .. } = event {
                steps += 1;
                let d: String = detail.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect();
                lines.push(if d.is_empty() { name } else { format!("{} {}", name, d) });
                if !progress.is_empty() && last_edit.elapsed() >= EDIT_GAP {
                    let tail: Vec<&String> = lines.iter().rev().take(5).collect::<Vec<_>>().into_iter().rev().collect();
                    let body = format!("Working … {}s, {} steps\n{}", started.elapsed().as_secs(), steps, tail.iter().map(|l| format!("· {}", l)).collect::<Vec<_>>().join("\n"));
                    if hub.t.edit(chat, &progress, &body).is_ok() {
                        last_edit = Instant::now();
                    }
                }
            }
        };
        let outcome: Result<String, String> = crate::ask::with_session(&key, || match &blob {
            Some(name) => {
                let cancel = slot.cancel.lock().unwrap_or_else(|e| e.into_inner()).clone();
                *slot.blob_cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(cancel.clone());
                let r = crate::agentchat::send_message_report(&ctx, name, &message, Some(&cancel), &mut on).map(|r| r.text);
                *slot.blob_cancel.lock().unwrap_or_else(|e| e.into_inner()) = None;
                r
            }
            None => {
                let mut c = slot.chat.lock().unwrap_or_else(|e| e.into_inner());
                let r = c.turn_with(&ctx, &message, "", &mut on);
                if let Some(id) = c.session.clone() {
                    update_state(&self.ctx, |v| { v[self.kind]["sessions"][chat] = json!(id); });
                }
                r
            }
        });
        drop(on);
        self.close_asks_of(chat, "the turn ended");
        // The done note respects the edit gap too.
        let wait = EDIT_GAP.saturating_sub(last_edit.elapsed());
        if !wait.is_zero() {
            std::thread::sleep(wait.min(EDIT_GAP));
        }
        let secs = started.elapsed().as_secs();
        let done = match &outcome {
            Ok(_) => format!("Done · {}s · {} steps", secs, steps),
            Err(e) if e == "stopped" => format!("Stopped · {}s", secs),
            Err(_) => format!("Failed · {}s", secs),
        };
        if progress.is_empty() || self.t.edit(chat, &progress, &done).is_err() {
            self.say(chat, &done);
        }
        match outcome {
            Ok(answer) if !answer.trim().is_empty() => self.say(chat, &answer),
            Ok(_) => {}
            Err(e) if e == "stopped" => {}
            Err(e) => self.say(chat, &format!("The turn failed: {}", redact(&e.chars().take(600).collect::<String>(), &self.secrets))),
        }
    }

    // ---- questions and approvals ------------------------------------------------------------------------------

    fn close_asks_of(&self, chat: &str, why: &str) {
        let mut asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
        let tokens: Vec<String> = asks.iter().filter(|(_, a)| a.chat == chat).map(|(t, _)| t.clone()).collect();
        for t in tokens {
            if let Some(run) = asks.remove(&t) {
                let closed: Vec<crate::ask::Answer> = run.questions.iter().map(|_| crate::ask::Answer::closed()).collect();
                let _ = std::fs::write(&run.ans, crate::ask::answers_file(&closed));
                if !run.msg.is_empty() {
                    let _ = self.t.edit(chat, &run.msg, &format!("(question closed: {})", why));
                }
            }
        }
    }

    /// A request file of the agent becomes a message with buttons in the chat of its session.
    pub fn offer(self: &Arc<Self>, id: &str, body: &Value) {
        let (req, ans) = (self.ask_dir.join(format!("{}.req", id)), self.ask_dir.join(format!("{}.ans", id)));
        let questions = crate::ask::parse_questions(&body["questions"]).unwrap_or_default();
        let session = body["session"].as_str().unwrap_or("");
        let chat = session.strip_prefix(&format!("bot:{}:", self.kind)).map(String::from).or_else(|| {
            let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let busy: Vec<&String> = slots.iter().filter(|(_, s)| s.busy.load(Ordering::SeqCst)).map(|(c, _)| c).collect();
            if busy.len() == 1 { Some(busy[0].clone()) } else { None }
        });
        let Some(chat) = chat.filter(|_| !questions.is_empty()) else {
            let _ = std::fs::write(&ans, crate::ask::answers_file(&questions.iter().map(|_| crate::ask::Answer::closed()).collect::<Vec<_>>()));
            return;
        };
        let token = hex_token();
        let run = AskRun { chat: chat.clone(), req, ans, answers: Vec::new(), questions, cur: 0, picked: Vec::new(), msg: String::new(), deadline: body["deadline"].as_u64().unwrap_or_else(|| crate::ask::now_secs() + crate::ask::timeout_secs(&self.ctx)) };
        self.asks.lock().unwrap_or_else(|e| e.into_inner()).insert(token.clone(), run);
        self.show_question(&token);
    }

    fn buttons_for(token: &str, q: &crate::ask::Question, qi: usize, multi_picked: &[String]) -> Vec<Button> {
        let mut out: Vec<Button> = q.options.iter().enumerate().filter(|(_, o)| !o.label.to_lowercase().contains("always"))
            .map(|(oi, o)| Button { label: if multi_picked.contains(&o.label) { format!("✓ {}", o.label) } else { o.label.clone() }, data: format!("q:{}:{}:{}", token, qi, oi) }).collect();
        if q.multi_select {
            out.push(Button { label: "Done".to_string(), data: format!("q:{}:{}:done", token, qi) });
        }
        out
    }

    fn show_question(&self, token: &str) {
        let (chat, text, buttons, typed) = {
            let asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(run) = asks.get(token) else { return };
            let q = &run.questions[run.cur];
            let mut text = format!("**{}**\n{}", if q.header.is_empty() { "Question" } else { &q.header }, q.question);
            if !q.diff.is_empty() {
                text.push_str(&format!("\n```\n{}\n```", q.diff.chars().take(1500).collect::<String>()));
            }
            for o in q.options.iter().filter(|o| !o.description.is_empty() && !o.label.to_lowercase().contains("always")) {
                text.push_str(&format!("\n· {}: {}", o.label, o.description));
            }
            if q.allow_text {
                text.push_str("\nOr answer with a message.");
            }
            (run.chat.clone(), text, Hub::buttons_for(token, q, run.cur, &run.picked), q.allow_text)
        };
        let sent = self.t.send(&chat, &text, &buttons).unwrap_or_default();
        if let Some(run) = self.asks.lock().unwrap_or_else(|e| e.into_inner()).get_mut(token) {
            run.msg = sent;
        }
        if typed {
            *self.slot(&chat).typed_wait.lock().unwrap_or_else(|e| e.into_inner()) = Some(token.to_string());
        }
    }

    fn typed_answer(&self, token: &str, chat: &str, text: &str) {
        self.finish_question(token, chat, crate::ask::Answer { labels: Vec::new(), text: Some(text.to_string()), closed: false });
    }

    fn finish_question(&self, token: &str, chat: &str, answer: crate::ask::Answer) {
        let (done, msg, summary) = {
            let mut asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(run) = asks.get_mut(token).filter(|r| r.chat == chat) else { return };
            let summary = answer.line();
            run.answers.push(answer);
            run.cur += 1;
            run.picked.clear();
            let msg = std::mem::take(&mut run.msg);
            if run.cur >= run.questions.len() {
                let run = asks.remove(token).unwrap();
                let _ = std::fs::write(&run.ans, crate::ask::answers_file(&run.answers));
                (true, msg, summary)
            } else {
                (false, msg, summary)
            }
        };
        if !msg.is_empty() {
            let _ = self.t.edit(chat, &msg, &format!("Answered: {}", summary));
        }
        if !done {
            self.show_question(token);
        }
    }

    fn on_button(self: &Arc<Self>, chat: &str, data: &str, id: &str) {
        let parts: Vec<&str> = data.split(':').collect();
        if parts.len() != 4 || parts[0] != "q" {
            let _ = self.t.ack_button(id, "unknown button");
            return;
        }
        let (token, qi, pick) = (parts[1], parts[2].parse::<usize>().unwrap_or(usize::MAX), parts[3]);
        enum Next { Answer(crate::ask::Answer), Redraw, Ignore }
        let next = {
            let mut asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
            match asks.get_mut(token) {
                // bound to the chat, to the request and to the question that is open now
                Some(run) if run.chat == chat && run.cur == qi => {
                    let q = &run.questions[run.cur];
                    if pick == "done" {
                        Next::Answer(crate::ask::Answer { labels: std::mem::take(&mut run.picked), text: None, closed: false })
                    } else {
                        match pick.parse::<usize>().ok().and_then(|oi| q.options.get(oi)).filter(|o| !o.label.to_lowercase().contains("always")) {
                            Some(o) if q.multi_select => {
                                if let Some(at) = run.picked.iter().position(|l| l == &o.label) { run.picked.remove(at); } else { run.picked.push(o.label.clone()); }
                                Next::Redraw
                            }
                            Some(o) => Next::Answer(crate::ask::Answer { labels: vec![o.label.clone()], text: None, closed: false }),
                            None => Next::Ignore,
                        }
                    }
                }
                _ => Next::Ignore,
            }
        };
        match next {
            Next::Answer(a) => {
                let _ = self.t.ack_button(id, "ok");
                self.finish_question(token, chat, a);
            }
            Next::Redraw => {
                let _ = self.t.ack_button(id, "ok");
                let (old, text, buttons) = {
                    let asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(run) = asks.get(token) else { return };
                    (run.msg.clone(), format!("Picked: {}. Press Done when ready.", if run.picked.is_empty() { "nothing yet".to_string() } else { run.picked.join(", ") }),
                     Hub::buttons_for(token, &run.questions[run.cur], run.cur, &run.picked))
                };
                // The buttons of a message cannot change in place on every transport: a new message carries the picks.
                let sent = self.t.send(chat, &text, &buttons).unwrap_or_default();
                if !old.is_empty() {
                    let _ = self.t.edit(chat, &old, "(see the message below)");
                }
                if let Some(run) = self.asks.lock().unwrap_or_else(|e| e.into_inner()).get_mut(token) {
                    run.msg = sent;
                }
            }
            Next::Ignore => {
                let _ = self.t.ack_button(id, "expired or not for this chat");
            }
        }
    }

    /// Looks at the request folder once. A request that waited past its deadline is closed.
    pub fn poll_asks_once(self: &Arc<Self>, seen: &mut HashSet<String>) {
        let Ok(entries) = std::fs::read_dir(&self.ask_dir) else { return };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(id) = name.strip_suffix(".ans") {
                if !self.ask_dir.join(format!("{}.req", id)).exists() {
                    let _ = std::fs::remove_file(e.path());
                }
                continue;
            }
            let Some(id) = name.strip_suffix(".req").map(String::from) else { continue };
            if !seen.insert(id.clone()) {
                continue;
            }
            let body: Value = std::fs::read_to_string(e.path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
            self.offer(&id, &body);
        }
        let now = crate::ask::now_secs();
        let late: Vec<(String, String)> = self.asks.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(_, a)| now > a.deadline || !a.req.exists()).map(|(t, a)| (t.clone(), a.chat.clone())).collect();
        for (t, chat) in late {
            if let Some(run) = self.asks.lock().unwrap_or_else(|e| e.into_inner()).remove(&t) {
                if run.req.exists() {
                    let _ = std::fs::write(&run.ans, crate::ask::answers_file(&run.questions.iter().map(|_| crate::ask::Answer::closed()).collect::<Vec<_>>()));
                }
                if !run.msg.is_empty() {
                    let _ = self.t.edit(&chat, &run.msg, "(question closed: no answer in time)");
                }
            }
        }
    }

    /// Starts the folder of the request files and the thread that watches it. The agent finds the folder through
    /// `PENELOPE_ASK_DIR`, also in the MCP child of a claude turn.
    pub fn start_ask_poller(self: &Arc<Self>) {
        if std::fs::create_dir_all(&self.ask_dir).is_err() {
            return;
        }
        std::env::set_var("PENELOPE_ASK_DIR", &self.ask_dir);
        let hub = self.clone();
        std::thread::spawn(move || {
            let mut seen = HashSet::new();
            while !hub.stop.load(Ordering::SeqCst) {
                hub.poll_asks_once(&mut seen);
                std::thread::sleep(Duration::from_millis(250));
            }
            let _ = std::fs::remove_dir_all(&hub.ask_dir);
        });
    }
}

fn hex_token() -> String {
    crate::mcpauth::random_bytes(5).unwrap_or_else(|_| vec![1, 2, 3, 4, 5]).iter().map(|b| format!("{:02x}", b)).collect()
}

// ---------------------------------------------------------------------------------------------------------------------
// The loops.
// ---------------------------------------------------------------------------------------------------------------------

/// Telegram: long polling with the offset kept in the state file, so a restart neither repeats nor loses an update.
pub fn run_telegram(ctx: &Ctx, hub: &Arc<Hub>, tg: &Telegram) -> Result<(), String> {
    let wait = ctx.cfg["bots"]["telegram"]["poll_secs"].as_u64().unwrap_or(25).min(50);
    let mut offset = read_state(ctx)["telegram"]["offset"].as_i64().unwrap_or(0);
    let mut failures = 0u32;
    while !hub.stop.load(Ordering::SeqCst) {
        match tg.get_updates(offset, wait) {
            Ok(updates) => {
                failures = 0;
                for u in updates {
                    if let Some(id) = u["update_id"].as_i64() {
                        offset = id + 1;
                    }
                    if let Some(inb) = telegram_inbound(&u) {
                        hub.handle(inb);
                    }
                    update_state(ctx, |v| { v["telegram"]["offset"] = json!(offset); });
                }
            }
            Err(e) => {
                failures += 1;
                hub.log(&format!("polling failed ({}): {}", failures, e));
                std::thread::sleep(Duration::from_secs(2u64.pow(failures.min(5))));
            }
        }
        if wait == 0 {
            break;          // a test pass: one round
        }
    }
    Ok(())
}

/// Slack: Socket Mode. The bot opens the websocket; Slack sends events and button presses as envelopes that must be
/// acknowledged by their `envelope_id`.
pub fn run_slack(ctx: &Ctx, hub: &Arc<Hub>, slack: &Slack, app_token: &str) -> Result<(), String> {
    let mut failures = 0u32;
    while !hub.stop.load(Ordering::SeqCst) {
        let url = match slack.open_socket(app_token) {
            Ok(u) => u,
            Err(e) => {
                failures += 1;
                hub.log(&format!("socket open failed ({}): {}", failures, e));
                std::thread::sleep(Duration::from_secs(2u64.pow(failures.min(5))));
                continue;
            }
        };
        let (mut socket, _) = match tungstenite::connect(url.as_str()) {
            Ok(s) => s,
            Err(e) => {
                failures += 1;
                hub.log(&format!("socket connect failed: {}", redact(&e.to_string(), &slack.api.secrets)));
                std::thread::sleep(Duration::from_secs(2u64.pow(failures.min(5))));
                continue;
            }
        };
        failures = 0;
        hub.log("slack socket connected");
        loop {
            if hub.stop.load(Ordering::SeqCst) {
                let _ = socket.close(None);
                return Ok(());
            }
            let msg = match socket.read() {
                Ok(m) => m,
                Err(e) => {
                    hub.log(&format!("slack socket ended: {}", redact(&e.to_string(), &slack.api.secrets)));
                    break;
                }
            };
            let tungstenite::Message::Text(text) = msg else { continue };
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if let Some(envelope) = v["envelope_id"].as_str() {
                let _ = socket.send(tungstenite::Message::Text(json!({"envelope_id": envelope}).to_string().into()));
            }
            match v["type"].as_str() {
                Some("disconnect") => break,
                Some("events_api") | Some("interactive") => {
                    if let Some(inb) = slack_inbound(&v["payload"]) {
                        hub.handle(inb);
                    }
                }
                _ => {}
            }
        }
        let _ = ctx;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------------
// The state for a settings screen.
// ---------------------------------------------------------------------------------------------------------------------

/// One bot is one process: a question of the agent finds its chat through `PENELOPE_ASK_DIR`, and a process has only one.
fn pidfile(ctx: &Ctx, kind: &str) -> std::path::PathBuf {
    bots_dir(ctx).join(format!("bot-{}.pid", kind))
}

fn running_pid(ctx: &Ctx, kind: &str) -> Option<u64> {
    // "PID START": a number the system gave to another program meanwhile has another start time and counts as ended.
    let text = std::fs::read_to_string(pidfile(ctx, kind)).ok()?;
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse::<u32>().ok()?;
    let start = parts.next()?.parse::<u64>().ok().filter(|s| *s > 0);
    if crate::ask::same_process(pid, start) { Some(pid as u64) } else { None }
}

fn write_pidfile(ctx: &Ctx, kind: &str, pid: u32) {
    let _ = std::fs::write(pidfile(ctx, kind), format!("{} {}", pid, crate::ask::pid_start(pid).unwrap_or(0)));
}

fn enabled(ctx: &Ctx) -> Vec<&'static str> {
    ["telegram", "slack"].into_iter().filter(|k| ctx.cfg["bots"][*k]["enabled"].as_bool() == Some(true) && token(ctx, k, "bot").is_some()).collect()
}

/// The bot processes this window started.
static HERE: Mutex<Vec<(&'static str, std::process::Child)>> = Mutex::new(Vec::new());

/// `THIS PROGRAM --root FOLDER bot run KIND`, without the approval folders of the interface that starts it.
fn child_command(ctx: &Ctx, kind: &str) -> Result<std::process::Command, String> {
    let mut cmd = std::process::Command::new(crate::platform::self_exe()?);
    cmd.arg("--root").arg(&ctx.root).args(["bot", "run", kind]).stdin(std::process::Stdio::null())
        .env_remove("PENELOPE_APPROVE_DIR").env_remove("PENELOPE_ASK_DIR").env_remove("PENELOPE_DESKTOP").env_remove(crate::governor::SLOT_ENV)
        .env(crate::governor::APP_ENV, crate::governor::this_program());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);                 // `kill_tree` ends the bot with everything it started
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);      // CREATE_NO_WINDOW
    }
    Ok(cmd)
}

/// Starts every enabled bot that has a token as a process below this window and returns their names. A bot that runs
/// already, here or elsewhere, stays as it is. The processes end with the window (`stop_here`, or on their own when
/// the window is gone).
pub fn start_here(ctx: &Ctx) -> Result<Vec<&'static str>, String> {
    let mut here = HERE.lock().unwrap_or_else(|e| e.into_inner());
    here.retain_mut(|(_, c)| matches!(c.try_wait(), Ok(None)));
    for kind in enabled(ctx) {
        if here.iter().any(|(k, _)| *k == kind) || running_pid(ctx, kind).is_some() { continue; }
        let child = child_command(ctx, kind)?.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().map_err(|e| format!("the bot did not start: {}", e))?;
        here.push((kind, child));
    }
    Ok(here.iter().map(|(k, _)| *k).collect())
}

/// Ends the bot processes this window started.
pub fn stop_here(ctx: &Ctx) {
    for kind in ["telegram", "slack"] { stop_one(ctx, kind); }
}

/// Ends the bot `kind` if this window started it. The other bot goes on.
pub fn stop_one(ctx: &Ctx, kind: &str) {
    let mut here = HERE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(at) = here.iter().position(|(k, _)| *k == kind) {
        let (_, mut child) = here.remove(at);
        crate::platform::kill_tree(child.id() as u64);
        let _ = child.wait();
        let _ = std::fs::remove_file(pidfile(ctx, kind));
    }
}

/// Stores a token after the service accepted it and returns the name of the bot. `slot` is `bot` or `app` (Slack).
/// Only the person's own input reaches this function; the answer never holds the token.
pub fn store_token(ctx: &Ctx, kind: &str, slot: &str, secret: &str) -> Result<String, String> {
    let secret = secret.trim();
    let name = match (kind, slot) {
        ("telegram", "bot") => Telegram::new(ctx, secret.to_string()).get_me().map(|n| format!("@{}", n)),
        ("slack", "bot") if secret.starts_with("xoxb-") => Slack::new(ctx, secret.to_string(), None).auth_test(),
        ("slack", "app") if secret.starts_with("xapp-") => Ok("app token".to_string()),
        ("slack", "bot") => Err("the Slack bot token starts with xoxb-".to_string()),
        ("slack", "app") => Err("the Slack app token starts with xapp-".to_string()),
        _ => Err(format!("unknown bot {:?}: telegram or slack", kind)),
    }.map_err(|e| redact(&e, &[secret.to_string()]))?;
    crate::auth::store(&if kind == "telegram" { "telegram-bot".to_string() } else { format!("slack-{}", slot) }, secret)?;
    Ok(name)
}

/// `{ "telegram": {...}, "slack": {...}, "service": ... }` for a settings page. No token, no code.
pub fn state(ctx: &Ctx) -> Value {
    let st = read_state(ctx);
    let one = |kind: &str| {
        let bot = token(ctx, kind, "bot");
        let app = if kind == "slack" { token(ctx, kind, "app") } else { None };
        let pairing = &st[kind]["pairing"];
        let left = pairing["expires"].as_u64().map(|e| e.saturating_sub(crate::ask::now_secs()));
        json!({
            "enabled": ctx.cfg["bots"][kind]["enabled"].as_bool().unwrap_or(false),
            "token": bot.as_ref().map(|(_, from)| *from).unwrap_or("none"),
            "app_token": app.as_ref().map(|(_, from)| *from).unwrap_or(if kind == "slack" { "none" } else { "-" }),
            "paired": st[kind]["paired"].as_array().map(|a| a.iter().map(|p| json!({"chat": p["chat"], "name": p["name"], "at": p["at"]})).collect::<Vec<_>>()).unwrap_or_default(),
            "pairing_open": left.map(|l| l > 0).unwrap_or(false),
            "pairing_seconds_left": left.unwrap_or(0),
            "max_file_mb": ctx.cfg["bots"][kind]["max_file_mb"].as_u64().unwrap_or(DEFAULT_MAX_FILE_MB),
            "running": running_pid(ctx, kind),
        })
    };
    json!({"telegram": one("telegram"), "slack": one("slack"), "service": service_state()})
}

/// Writes what a settings page may change: `{"telegram": {"enabled": bool, "max_file_mb": n, "token_env": "NAME"}, "slack": {...},
/// "unpair": {"kind": "telegram", "chat": "123"}}`. Tokens are not a field of this function.
pub fn save(ctx: &mut Ctx, patch: &Value) -> Result<(), String> {
    let mut cfg = ctx.cfg.clone();
    let mut paths: Vec<Vec<String>> = Vec::new();
    for kind in ["telegram", "slack"] {
        let p = &patch[kind];
        if let Some(b) = p["enabled"].as_bool() {
            cfg["bots"][kind]["enabled"] = json!(b);
            paths.push(vec!["bots".into(), kind.into(), "enabled".into()]);
        }
        if let Some(n) = p["max_file_mb"].as_u64() {
            if !(1..=50).contains(&n) {
                return Err("max_file_mb must be 1 to 50".to_string());
            }
            cfg["bots"][kind]["max_file_mb"] = json!(n);
            paths.push(vec!["bots".into(), kind.into(), "max_file_mb".into()]);
        }
        if let Some(name) = p["token_env"].as_str() {
            if !name.is_empty() && !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err("token_env names an environment variable: letters, digits and _ only".to_string());
            }
            cfg["bots"][kind]["token_env"] = json!(name);
            paths.push(vec!["bots".into(), kind.into(), "token_env".into()]);
        }
    }
    if let (Some(kind), Some(chat)) = (patch["unpair"]["kind"].as_str(), patch["unpair"]["chat"].as_str()) {
        if !matches!(kind, "telegram" | "slack") {
            return Err("unpair: kind is telegram or slack".to_string());
        }
        update_state(ctx, |v| {
            let mut paired = v[kind]["paired"].as_array().cloned().unwrap_or_default();
            paired.retain(|p| p["chat"].as_str() != Some(chat));
            v[kind]["paired"] = json!(paired);
        });
    }
    if !paths.is_empty() {
        let refs: Vec<Vec<&str>> = paths.iter().map(|p| p.iter().map(String::as_str).collect()).collect();
        let slices: Vec<&[&str]> = refs.iter().map(|p| p.as_slice()).collect();
        // The switch and the limits belong to the PC, so every project shows and uses the same ones.
        let copy = Ctx { root: bots_dir(ctx), cfg: cfg.clone() };
        crate::config::save_paths(&copy, &slices)?;
        ctx.cfg = cfg;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------------
// The service: a unit file per system.
// ---------------------------------------------------------------------------------------------------------------------

pub fn systemd_unit(exe: &str, workdir: &str) -> String {
    format!("[Unit]\nDescription=Penelope chat bot (Telegram, Slack)\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nType=simple\nExecStart=\"{exe}\" bot run\nWorkingDirectory={workdir}\nRestart=on-failure\nRestartSec=10\n\n[Install]\nWantedBy=default.target\n")
}

pub fn launchd_plist(exe: &str, workdir: &str) -> String {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>ai.laertes.penelope-bot</string>\n  <key>ProgramArguments</key><array><string>{exe}</string><string>bot</string><string>run</string></array>\n  <key>WorkingDirectory</key><string>{workdir}</string>\n  <key>RunAtLoad</key><true/>\n  <key>KeepAlive</key><true/>\n</dict>\n</plist>\n")
}

/// A text as its header says it is stored: the task file of Windows declares UTF-16, and `schtasks` refuses another one.
pub(crate) fn file_bytes(text: &str) -> Vec<u8> {
    if !text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>") { return text.as_bytes().to_vec(); }
    std::iter::once(0xFEFFu16).chain(text.encode_utf16()).flat_map(u16::to_le_bytes).collect()
}

pub fn task_xml(exe: &str, workdir: &str) -> String {
    format!("<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n  <Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers>\n  <Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure><ExecutionTimeLimit>PT0S</ExecutionTimeLimit></Settings>\n  <Actions Context=\"Author\"><Exec><Command>{exe}</Command><Arguments>bot run</Arguments><WorkingDirectory>{workdir}</WorkingDirectory></Exec></Actions>\n</Task>\n")
}

fn unit_path() -> std::path::PathBuf {
    let home = crate::platform::home();
    if cfg!(target_os = "macos") {
        home.join("Library").join("LaunchAgents").join("ai.laertes.penelope-bot.plist")
    } else if cfg!(windows) {
        crate::platform::penelope_home().join("penelope-bot-task.xml")
    } else {
        home.join(".config").join("systemd").join("user").join("penelope-bot.service")
    }
}

fn service_state() -> Value {
    json!({"unit": unit_path().display().to_string(), "installed": unit_path().is_file()})
}

fn service_commands(start: bool) -> Vec<Vec<String>> {
    let path = unit_path().display().to_string();
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    if cfg!(target_os = "macos") {
        if start { vec![s(&["launchctl", "load", "-w", &path])] } else { vec![s(&["launchctl", "unload", &path])] }
    } else if cfg!(windows) {
        if start { vec![s(&["schtasks", "/Create", "/TN", "PenelopeBot", "/XML", &path, "/F"]), s(&["schtasks", "/Run", "/TN", "PenelopeBot"])] } else { vec![s(&["schtasks", "/End", "/TN", "PenelopeBot"])] }
    } else if start {
        vec![s(&["systemctl", "--user", "daemon-reload"]), s(&["systemctl", "--user", "enable", "--now", "penelope-bot.service"])]
    } else {
        vec![s(&["systemctl", "--user", "stop", "penelope-bot.service"])]
    }
}

/// Writes the unit file and returns its text. Starts nothing.
pub fn write_unit(ctx: &Ctx) -> Result<(std::path::PathBuf, String), String> {
    let exe = crate::platform::installed_exe().or_else(|| crate::platform::self_exe().ok()).ok_or("cannot find this program")?.display().to_string();
    let workdir = ctx.root.parent().map(|p| p.display().to_string()).unwrap_or_else(|| ".".to_string());
    let text = if cfg!(target_os = "macos") { launchd_plist(&exe, &workdir) } else if cfg!(windows) { task_xml(&exe, &workdir) } else { systemd_unit(&exe, &workdir) };
    let path = unit_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, file_bytes(&text)).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    Ok((path, text))
}

// ---------------------------------------------------------------------------------------------------------------------
// `penelope bot`.
// ---------------------------------------------------------------------------------------------------------------------

pub const USAGE: &str = "penelope bot setup telegram|slack   store the token, open a pairing code for 10 minutes\npenelope bot status               tokens (where from), paired chats, running, service\npenelope bot run [telegram|slack] answer in the foreground\npenelope bot install [--print]    write the user service unit, print it, start it (not with --print)\npenelope bot stop                 stop the service and a running bot\npenelope bot test                 check the tokens and send one line to each paired chat";

fn read_secret(prompt: &str) -> Result<String, String> {
    use std::io::{BufRead, Write};
    eprint!("{}", prompt);
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(line.trim().to_string())
}

fn make_transport(ctx: &Ctx, kind: &str) -> Result<(Arc<dyn Transport>, Vec<String>, Option<String>), String> {
    match kind {
        "telegram" => {
            let (t, _) = token(ctx, "telegram", "bot").ok_or("No Telegram token. Run: penelope bot setup telegram (or set PENELOPE_TELEGRAM_TOKEN).")?;
            Ok((Arc::new(Telegram::new(ctx, t.clone())), vec![t], None))
        }
        "slack" => {
            let (b, _) = token(ctx, "slack", "bot").ok_or("No Slack bot token. Run: penelope bot setup slack (or set PENELOPE_SLACK_BOT_TOKEN).")?;
            let app = token(ctx, "slack", "app").map(|(a, _)| a);
            let mut secrets = vec![b.clone()];
            secrets.extend(app.clone());
            Ok((Arc::new(Slack::new(ctx, b, app.clone())), secrets, app))
        }
        other => Err(format!("unknown bot {:?}: telegram or slack", other)),
    }
}

pub fn cli(ctx: &mut Ctx, args: &[String]) -> Result<String, String> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let kind = args.get(1).map(String::as_str).unwrap_or("");
    match sub {
        "setup" => setup(ctx, kind),
        "status" => Ok(status_text(ctx)),
        "run" => run_cli(ctx, kind),
        "install" => {
            let (path, text) = write_unit(ctx)?;
            let mut out = format!("unit written: {}\n\n{}", path.display(), text);
            if args.iter().any(|a| a == "--print") {
                out.push_str("\nNot started (--print). Start it with: penelope bot install");
                return Ok(out);
            }
            for cmd in service_commands(true) {
                match std::process::Command::new(&cmd[0]).args(&cmd[1..]).output() {
                    Ok(o) if o.status.success() => out.push_str(&format!("\nran: {}", cmd.join(" "))),
                    Ok(o) => return Err(format!("{}\n`{}` ended with {}: {}", out, cmd.join(" "), o.status, String::from_utf8_lossy(&o.stderr).trim())),
                    Err(e) => return Err(format!("{}\n`{}` did not start: {}", out, cmd.join(" "), e)),
                }
            }
            Ok(out)
        }
        "stop" => {
            let mut out = Vec::new();
            for cmd in service_commands(false) {
                match std::process::Command::new(&cmd[0]).args(&cmd[1..]).output() {
                    Ok(o) if o.status.success() => out.push(format!("ran: {}", cmd.join(" "))),
                    _ => out.push(format!("no service to stop ({})", cmd.join(" "))),
                }
            }
            let mut found = false;
            for kind in ["telegram", "slack"] {
                if let Some(pid) = running_pid(ctx, kind).filter(|p| *p != std::process::id() as u64) {
                    crate::platform::kill_tree(pid);
                    let _ = std::fs::remove_file(pidfile(ctx, kind));
                    out.push(format!("stopped the {} bot, process {}", kind, pid));
                    found = true;
                }
            }
            if !found { out.push("no foreground bot process".to_string()); }
            Ok(out.join("\n"))
        }
        "test" => test_cmd(ctx),
        _ => Err(format!("usage:\n{}", USAGE)),
    }
}

fn setup(ctx: &mut Ctx, kind: &str) -> Result<String, String> {
    let mut out = String::new();
    match kind {
        "telegram" => {
            let t = match token(ctx, "telegram", "bot") {
                Some((t, _)) => t,
                None => {
                    let t = read_secret("Telegram bot token from @BotFather (not shown in any log): ")?;
                    crate::auth::store("telegram-bot", &t)?;
                    t
                }
            };
            let tg = Telegram::new(ctx, t);
            let name = tg.get_me()?;
            out.push_str(&format!("Telegram bot @{} reached.\n", name));
            tg.set_commands();
        }
        "slack" => {
            let b = match token(ctx, "slack", "bot") {
                Some((b, _)) => b,
                None => {
                    let b = read_secret("Slack bot token (xoxb-…): ")?;
                    crate::auth::store("slack-bot", &b)?;
                    b
                }
            };
            if token(ctx, "slack", "app").is_none() {
                let a = read_secret("Slack app-level token for Socket Mode (xapp-…): ")?;
                crate::auth::store("slack-app", &a)?;
            }
            let app = token(ctx, "slack", "app").map(|(a, _)| a);
            let user = Slack::new(ctx, b, app).auth_test()?;
            out.push_str(&format!("Slack bot {} reached.\n", user));
        }
        other => return Err(format!("unknown bot {:?}: telegram or slack", other)),
    }
    save(ctx, &json!({kind: {"enabled": true}}))?;
    let code = start_pairing(ctx, kind);
    out.push_str(&format!("\nPairing code: {}\nSend it to the bot in a private chat within 10 minutes (5 tries). Then run: penelope bot run\nThe token is stored in the credential store, not in config.json.", code));
    Ok(out)
}

fn status_text(ctx: &Ctx) -> String {
    let s = state(ctx);
    let mut out = String::new();
    for kind in ["telegram", "slack"] {
        let k = &s[kind];
        out.push_str(&format!("{}: {} · token {}{} · paired {} · pairing {}\n", kind, if k["enabled"].as_bool() == Some(true) { "enabled" } else { "off" }, k["token"].as_str().unwrap_or("none"),
                              if kind == "slack" { format!(" · app token {}", k["app_token"].as_str().unwrap_or("none")) } else { String::new() },
                              k["paired"].as_array().map(|a| a.iter().map(|p| format!("{} ({})", p["chat"].as_str().unwrap_or(""), p["name"].as_str().unwrap_or(""))).collect::<Vec<_>>().join(", ")).filter(|t| !t.is_empty()).unwrap_or_else(|| "none".to_string()),
                              if k["pairing_open"].as_bool() == Some(true) { format!("open, {} s left", k["pairing_seconds_left"]) } else { "closed".to_string() }));
    }
    let pids: Vec<String> = ["telegram", "slack"].iter().filter_map(|k| s[*k]["running"].as_u64().map(|p| format!("{} pid {}", k, p))).collect();
    out.push_str(&format!("running: {}\nservice unit: {} ({})\n", if pids.is_empty() { "no".to_string() } else { pids.join(", ") }, s["service"]["unit"].as_str().unwrap_or(""),
                          if s["service"]["installed"].as_bool() == Some(true) { "written" } else { "not written" }));
    out
}

fn run_cli(ctx: &mut Ctx, only: &str) -> Result<String, String> {
    let kinds: Vec<&'static str> = match only {
        "telegram" => vec!["telegram"],
        "slack" => vec!["slack"],
        "" | "all" => enabled(ctx),
        other => return Err(format!("unknown bot {:?}: telegram or slack", other)),
    };
    if kinds.is_empty() {
        return Err("No bot is set up. Run: penelope bot setup telegram (or slack).".to_string());
    }
    if let [kind] = kinds[..] {
        return run_one(ctx, kind);
    }
    let mut children = Vec::new();
    for kind in kinds {
        children.push(child_command(ctx, kind)?.spawn().map_err(|e| format!("the {} bot did not start: {}", kind, e))?);
    }
    for c in children.iter_mut() { let _ = c.wait(); }
    Ok("bots ended".to_string())
}

fn run_one(ctx: &Ctx, kind: &'static str) -> Result<String, String> {
    let me = std::process::id();
    if let Some(pid) = running_pid(ctx, kind).filter(|p| *p != me as u64) {
        return Err(format!("The {} bot already runs (pid {}). penelope bot stop ends it.", kind, pid));
    }
    let (t, secrets, app) = make_transport(ctx, kind)?;
    let hub = Hub::new(ctx, t, secrets);
    // Question folders of a bot that ended by a signal: this one is the only bot of its kind here.
    let old = format!("ask-bot-{}-", kind);
    for e in std::fs::read_dir(&ctx.root).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(&old) { let _ = std::fs::remove_dir_all(e.path()); }
    }
    hub.start_ask_poller();
    write_pidfile(ctx, kind, me);
    // A bot of a window ends with it, also when the window crashed.
    let window = crate::governor::app();
    if !window.is_empty() {
        let file = pidfile(ctx, kind);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(5));
            if crate::governor::app_gone(&window) {
                let _ = std::fs::remove_file(&file);
                std::process::exit(0);
            }
        });
    }
    eprintln!("penelope bot: {} running (Ctrl-C ends it)", kind);
    let r = if kind == "telegram" {
        let (token, _) = token(ctx, "telegram", "bot").unwrap_or_default();
        run_telegram(ctx, &hub, &Telegram::new(ctx, token))
    } else {
        let (b, _) = token(ctx, "slack", "bot").unwrap_or_default();
        run_slack(ctx, &hub, &Slack::new(ctx, b, app.clone()), &app.unwrap_or_default())
    };
    let _ = std::fs::remove_file(pidfile(ctx, kind));
    r.map(|_| "bot ended".to_string()).map_err(|e| redact(&e, &[]))
}

/// One line to every chat paired with the Telegram bot. Ok(0) when there is no token or no paired chat.
pub fn notify_paired(ctx: &Ctx, text: &str) -> Result<usize, String> {
    let chats = read_state(ctx)["telegram"]["paired"].as_array().cloned().unwrap_or_default();
    if chats.is_empty() || token(ctx, "telegram", "bot").is_none() {
        return Ok(0);
    }
    let (t, secrets, _) = make_transport(ctx, "telegram")?;
    for p in &chats {
        t.send(p["chat"].as_str().unwrap_or(""), text, &[]).map_err(|e| format!("telegram: {}", redact(&e, &secrets)))?;
    }
    Ok(chats.len())
}

fn test_cmd(ctx: &Ctx) -> Result<String, String> {
    let mut out = Vec::new();
    for kind in ["telegram", "slack"] {
        if token(ctx, kind, "bot").is_none() {
            out.push(format!("{}: no token", kind));
            continue;
        }
        let (t, secrets, _) = make_transport(ctx, kind)?;
        let reached = if kind == "telegram" {
            let (tok, _) = token(ctx, "telegram", "bot").unwrap_or_default();
            Telegram::new(ctx, tok).get_me().map(|n| format!("@{}", n))
        } else {
            let (b, _) = token(ctx, "slack", "bot").unwrap_or_default();
            Slack::new(ctx, b, None).auth_test()
        };
        match reached {
            Ok(n) => out.push(format!("{}: reached {}", kind, n)),
            Err(e) => {
                out.push(format!("{}: {}", kind, redact(&e, &secrets)));
                continue;
            }
        }
        for p in read_state(ctx)[kind]["paired"].as_array().cloned().unwrap_or_default() {
            let chat = p["chat"].as_str().unwrap_or("");
            match t.send(chat, "Penelope bot test: this chat is paired.", &[]) {
                Ok(_) => out.push(format!("{}: test line sent to chat {}", kind, chat)),
                Err(e) => out.push(format!("{}: send to {} failed: {}", kind, chat, redact(&e, &secrets))),
            }
        }
    }
    Ok(out.join("\n"))
}

/// Sends one line to every paired chat of each switched-on bot and returns how many chats were reached.
/// No token, no pairing or no network gives 0. A failed send is skipped, nothing here panics.
pub fn report(ctx: &Ctx, text: &str) -> usize {
    let mut reached = 0;
    for kind in enabled(ctx) {
        let Ok((t, secrets, _)) = make_transport(ctx, kind) else { continue };
        let one_line = text.replace(['\n', '\r'], " ");
        let line: String = redact(&one_line, &secrets).chars().take(300).collect();
        for p in read_state(ctx)[kind]["paired"].as_array().cloned().unwrap_or_default() {
            let chat = p["chat"].as_str().unwrap_or("");
            if !chat.is_empty() && t.send(chat, &line, &[]).is_ok() {
                reached += 1;
            }
        }
    }
    reached
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "123456789:AAFakeTokenFakeTokenFakeTokenFake12345";

    fn project(tag: &str) -> Ctx {
        let dir = std::env::temp_dir().join(format!("penelope-bots-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["bots"] = json!({"backoff_ms": 1, "telegram": {"max_file_mb": 1}});
        ctx
    }

    /// A transport that records what the hub does and never touches a network.
    #[derive(Default)]
    struct Mock {
        sent: Mutex<Vec<(String, String, Vec<Button>)>>,
        edits: Mutex<Vec<(String, String)>>,
        acks: Mutex<Vec<String>>,
        files: Mutex<Vec<String>>,
    }
    impl Transport for Mock {
        fn kind(&self) -> &'static str { "telegram" }
        fn send(&self, chat: &str, text: &str, buttons: &[Button]) -> Result<String, String> {
            let mut s = self.sent.lock().unwrap();
            s.push((chat.to_string(), text.to_string(), buttons.to_vec()));
            Ok(format!("m{}", s.len()))
        }
        fn edit(&self, chat: &str, msg: &str, text: &str) -> Result<(), String> {
            self.edits.lock().unwrap().push((format!("{}:{}", chat, msg), text.to_string()));
            Ok(())
        }
        fn send_file(&self, _chat: &str, name: &str, _data: &[u8], _caption: &str) -> Result<(), String> {
            self.files.lock().unwrap().push(name.to_string());
            Ok(())
        }
        fn download(&self, f: &FileRef) -> Result<Vec<u8>, String> { Ok(format!("content of {}", f.name).into_bytes()) }
        fn ack_button(&self, _id: &str, text: &str) -> Result<(), String> {
            self.acks.lock().unwrap().push(text.to_string());
            Ok(())
        }
    }

    fn msg(chat: &str, user: &str, text: &str) -> Inbound {
        Inbound::Message { chat: chat.to_string(), user: user.to_string(), name: "n".to_string(), text: text.to_string(), files: Vec::new() }
    }

    #[test]
    fn a_token_never_survives_in_a_text() {
        let url = format!("error sending request for url (https://api.telegram.org/bot{}/getUpdates): connection refused", TOKEN);
        let said = redact(&url, &[]);
        assert!(!said.contains("AAFake") && !said.contains("123456789:"), "{}", said);
        assert!(!redact(&format!("auth failed for xoxb-1234567890-abcdefghij and xapp-1-A0123456789-abcdef"), &[]).contains("1234567890-abc"));
        assert_eq!(redact("secret-value-12 here", &["secret-value-12".to_string()]), "*** here");
    }

    #[test]
    fn long_text_splits_at_the_limit_and_keeps_code_fences_whole() {
        let para = "word ".repeat(300);
        let text = format!("{}\n\n{}\n\n{}", para, para, para);
        let parts = split_text(&text, 1000);
        assert!(parts.len() >= 3 && parts.iter().all(|p| p.chars().count() <= 1000), "{:?}", parts.iter().map(|p| p.len()).collect::<Vec<_>>());
        let code = format!("```\n{}\n```", "line of code\n".repeat(200));
        let parts = split_text(&code, 500);
        assert!(parts.len() > 1);
        for p in &parts {
            assert_eq!(p.matches("```").count() % 2, 0, "every chunk closes its fence: {}", p);
            assert!(p.chars().count() <= 500);
        }
        assert_eq!(split_text("short", 4000), vec!["short".to_string()]);
        assert!(split_text(&"x".repeat(9000), 4000).iter().all(|p| p.chars().count() <= 4000), "a text without a space is still cut");
    }

    #[test]
    fn markdown_becomes_telegram_html_and_slack_mrkdwn() {
        let md = "# Title\nSome **bold** and `a<b` code, [site](https://example.com/a?x=1&y=2).\n```rust\nlet a = 1 < 2;\n```\n";
        let html = telegram_html(md);
        assert!(html.contains("<b>Title</b>") && html.contains("<b>bold</b>") && html.contains("<code>a&lt;b</code>"), "{}", html);
        assert!(html.contains("<a href=\"https://example.com/a?x=1&amp;y=2\">site</a>") && html.contains("<pre>let a = 1 &lt; 2;</pre>"), "{}", html);
        let sl = slack_mrkdwn(md);
        assert!(sl.contains("*Title*") && sl.contains("*bold*") && sl.contains("<https://example.com/a?x=1&amp;y=2|site>") && sl.contains("```\nlet a = 1 &lt; 2;\n```"), "{}", sl);
        assert!(!telegram_html("a < b & c").contains("a < b"), "plain angle brackets are escaped");
    }

    #[test]
    fn updates_become_events_and_only_private_chats_count() {
        let m = json!({"update_id": 1, "message": {"chat": {"id": 42, "type": "private"}, "from": {"id": 42, "username": "ann"}, "text": "hi"}});
        assert_eq!(telegram_inbound(&m), Some(Inbound::Message { chat: "42".into(), user: "42".into(), name: "ann".into(), text: "hi".into(), files: vec![] }));
        let group = json!({"message": {"chat": {"id": -5, "type": "supergroup"}, "from": {"id": 42}, "text": "hi"}});
        assert_eq!(telegram_inbound(&group), None);
        let doc = json!({"message": {"chat": {"id": 42, "type": "private"}, "from": {"id": 42}, "caption": "see", "document": {"file_id": "F1", "file_name": "a.txt", "file_size": 12, "mime_type": "text/plain"}}});
        match telegram_inbound(&doc) { Some(Inbound::Message { files, text, .. }) => assert!(files[0].id == "F1" && text == "see"), other => panic!("{:?}", other) }
        let cb = json!({"callback_query": {"id": "c1", "from": {"id": 42}, "data": "q:ab:0:1", "message": {"chat": {"id": 42}}}});
        assert_eq!(telegram_inbound(&cb), Some(Inbound::Button { chat: "42".into(), user: "42".into(), data: "q:ab:0:1".into(), id: "c1".into() }));
        let slack = json!({"type": "event_callback", "event": {"type": "message", "channel_type": "im", "channel": "D1", "user": "U1", "text": "yo"}});
        assert!(matches!(slack_inbound(&slack), Some(Inbound::Message { .. })));
        let from_bot = json!({"type": "event_callback", "event": {"type": "message", "channel_type": "im", "channel": "D1", "user": "U1", "bot_id": "B1", "text": "echo"}});
        assert_eq!(slack_inbound(&from_bot), None);
        let channel = json!({"type": "event_callback", "event": {"type": "message", "channel_type": "channel", "channel": "C1", "user": "U1", "text": "yo"}});
        assert_eq!(slack_inbound(&channel), None);
        let act = json!({"type": "block_actions", "user": {"id": "U1"}, "channel": {"id": "D1"}, "actions": [{"action_id": "q:t:0:1"}]});
        assert!(matches!(slack_inbound(&act), Some(Inbound::Button { .. })));
    }

    #[test]
    fn pairing_needs_the_code_in_time_with_five_tries_and_unknown_senders_get_no_answer() {
        let ctx = project("pair");
        let mock = Arc::new(Mock::default());
        let hub = Hub::new(&ctx, mock.clone(), vec![]);
        // no code open: no answer at all
        hub.handle(msg("7", "7", "hello"));
        assert!(mock.sent.lock().unwrap().is_empty());
        let code = start_pairing(&ctx, "telegram");
        for _ in 0..4 {
            hub.handle(msg("7", "7", "WRONGCODE"));
        }
        assert!(mock.sent.lock().unwrap().is_empty(), "wrong codes get no answer");
        assert!(!is_paired(&ctx, "telegram", "7", "7"));
        // the fifth wrong try closes the code, the right code no longer works
        hub.handle(msg("7", "7", "WRONGCODE"));
        hub.handle(msg("7", "7", &code));
        assert!(!is_paired(&ctx, "telegram", "7", "7") && mock.sent.lock().unwrap().is_empty());
        // a fresh code works, in lower case too
        let code = start_pairing(&ctx, "telegram");
        hub.handle(msg("7", "7", &code.to_lowercase()));
        assert!(is_paired(&ctx, "telegram", "7", "7"));
        assert!(mock.sent.lock().unwrap()[0].1.starts_with("Paired"));
        // an expired code
        let code = start_pairing(&ctx, "telegram");
        update_state(&ctx, |v| v["telegram"]["pairing"]["expires"] = json!(crate::ask::now_secs() - 1));
        hub.handle(msg("8", "8", &code));
        assert!(!is_paired(&ctx, "telegram", "8", "8"));
        // the log holds the unknown sender once and never the text
        let log = std::fs::read_to_string(ctx.root.join("bots.log")).unwrap();
        assert_eq!(log.matches("user 7 chat 7").count() + log.matches("chat 7 paired").count(), 2, "{}", log);
        assert!(!log.contains("WRONGCODE") && !log.contains(&code));
        // the state file holds no token
        assert!(!std::fs::read_to_string(state_path(&ctx)).unwrap().contains("token"));
    }

    #[test]
    fn commands_of_a_paired_chat_answer_and_a_stranger_cannot_use_them() {
        let ctx = project("cmd");
        let mock = Arc::new(Mock::default());
        let hub = Hub::new(&ctx, mock.clone(), vec![]);
        hub.handle(msg("9", "9", "/status"));
        assert!(mock.sent.lock().unwrap().is_empty());
        let code = start_pairing(&ctx, "telegram");
        hub.handle(msg("9", "9", &code));
        mock.sent.lock().unwrap().clear();
        hub.handle(msg("9", "9", "/help"));
        hub.handle(msg("9", "9", "/status@penelope_bot"));
        hub.handle(msg("9", "9", "/stop"));
        hub.handle(msg("9", "9", "/new"));
        hub.handle(msg("9", "9", "/blob"));
        hub.handle(msg("9", "9", "/file ../../etc/passwd"));
        hub.handle(msg("9", "9", "/get nosuchsha"));
        let sent: Vec<String> = mock.sent.lock().unwrap().iter().map(|s| s.1.clone()).collect();
        assert!(sent[0].contains("/blob NAME text") && sent[1].contains("telegram") && sent[1].contains("idle"), "{:?}", sent);
        assert_eq!(sent[2], "Nothing is running.");
        assert_eq!(sent[3], "New session.");
        assert!(sent[4].starts_with("Usage: /blob"));
        assert!(sent[5].contains("no file of this project") && sent[6].contains("No such attachment"), "{:?}", sent);
    }

    #[test]
    fn an_approval_arrives_as_buttons_and_only_the_paired_chat_with_the_request_id_can_answer() {
        let ctx = project("ask");
        let mock = Arc::new(Mock::default());
        let hub = Hub::new(&ctx, mock.clone(), vec![]);
        std::fs::create_dir_all(&hub.ask_dir).unwrap();
        let code = start_pairing(&ctx, "telegram");
        hub.handle(msg("5", "5", &code));
        mock.sent.lock().unwrap().clear();
        let q = crate::permissions::question("write", &json!({"path": "a.txt"}));
        let id = "1-2";
        let (req, ans) = (hub.ask_dir.join(format!("{}.req", id)), hub.ask_dir.join(format!("{}.ans", id)));
        let body = json!({"kind": "questions", "questions": crate::ask::questions_to_value(&[q]), "deadline": crate::ask::now_secs() + 60, "session": "bot:telegram:5"});
        std::fs::write(&req, body.to_string()).unwrap();
        let mut seen = HashSet::new();
        hub.poll_asks_once(&mut seen);
        let sent = mock.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "{:?}", sent.iter().map(|s| s.1.clone()).collect::<Vec<_>>());
        let labels: Vec<&str> = sent[0].2.iter().map(|b| b.label.as_str()).collect();
        assert_eq!(labels, ["No", "Yes, this time", "Yes, for this session"], "the answer that writes the settings is not offered: {:?}", labels);
        let yes = sent[0].2[1].data.clone();
        assert!(yes.starts_with("q:") && yes.ends_with(":0:1"));
        // a button from another chat, even a paired one, changes nothing
        update_state(&ctx, |v| { v["telegram"]["paired"] = json!([{"chat": "5", "user": "5"}, {"chat": "6", "user": "6"}]); });
        hub.handle(Inbound::Button { chat: "6".into(), user: "6".into(), data: yes.clone(), id: "x".into() });
        assert!(!ans.exists(), "the answer is bound to the chat of the question");
        // an unpaired sender cannot press it either
        hub.handle(Inbound::Button { chat: "5".into(), user: "99".into(), data: yes.clone(), id: "y".into() });
        assert!(!ans.exists());
        // a forged request id changes nothing
        hub.handle(Inbound::Button { chat: "5".into(), user: "5".into(), data: yes.replace("q:", "q:ff").to_string(), id: "z".into() });
        assert!(!ans.exists());
        // the real button from the right chat answers, once
        hub.handle(Inbound::Button { chat: "5".into(), user: "5".into(), data: yes.clone(), id: "ok".into() });
        let reply = crate::ask::parse_reply(&std::fs::read_to_string(&ans).unwrap(), 1);
        match reply { crate::ask::Reply::Answers(a) => assert_eq!(a[0].labels, vec!["Yes, this time".to_string()]), other => panic!("{:?}", other) }
        assert!(mock.edits.lock().unwrap().iter().any(|e| e.1.starts_with("Answered")));
        let _ = std::fs::remove_file(&ans);
        hub.handle(Inbound::Button { chat: "5".into(), user: "5".into(), data: yes, id: "again".into() });
        assert!(!ans.exists(), "a second press of the same button does nothing");
        // a request without a chat of its own session and no running turn is closed, not left to wait
        std::fs::write(hub.ask_dir.join("2-3.req"), json!({"questions": [{"question": "q?", "header": "h", "options": [{"label": "a"}, {"label": "b"}]}], "session": "other"}).to_string()).unwrap();
        hub.poll_asks_once(&mut seen);
        assert!(hub.ask_dir.join("2-3.ans").exists());
    }

    #[test]
    fn a_stopped_turn_closes_its_open_question() {
        let ctx = project("stopask");
        let mock = Arc::new(Mock::default());
        let hub = Hub::new(&ctx, mock.clone(), vec![]);
        std::fs::create_dir_all(&hub.ask_dir).unwrap();
        hub.handle(msg("4", "4", &start_pairing(&ctx, "telegram")));
        let body = json!({"questions": [{"question": "Delete?", "header": "Approval", "options": [{"label": "Once"}, {"label": "Deny"}]}], "session": "bot:telegram:4", "deadline": crate::ask::now_secs() + 60});
        std::fs::write(hub.ask_dir.join("9-9.req"), body.to_string()).unwrap();
        hub.poll_asks_once(&mut HashSet::new());
        hub.handle(msg("4", "4", "/stop"));
        let reply = crate::ask::parse_reply(&std::fs::read_to_string(hub.ask_dir.join("9-9.ans")).unwrap(), 1);
        assert_eq!(reply, crate::ask::Reply::Closed);
    }

    #[test]
    fn telegram_sends_with_html_and_retries_plain_text_when_the_formatting_is_refused() {
        let refused = json!({"ok": false, "description": "Bad Request: can't parse entities: Unsupported start tag"}).to_string();
        let ok = json!({"ok": true, "result": {"message_id": 77}}).to_string();
        let (address, seen) = crate::llm::fake::serve(vec![(400, refused), (200, ok)]);
        let mut ctx = project("tgsend");
        ctx.cfg["bots"]["telegram"]["api_base"] = json!(address);
        let tg = Telegram::new(&ctx, TOKEN.to_string());
        let id = tg.send("42", "**bold** text", &[Button { label: "Yes".into(), data: "q:a:0:0".into() }]).unwrap();
        assert_eq!(id, "77");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].path.ends_with("/sendMessage") && seen[0].body["parse_mode"] == "HTML" && seen[0].body["text"] == "<b>bold</b> text");
        assert!(seen[1].body.get("parse_mode").is_none() && seen[1].body["text"] == "**bold** text", "plain retry: {}", seen[1].body);
        assert_eq!(seen[1].body["reply_markup"]["inline_keyboard"][0][0]["callback_data"], "q:a:0:0");
    }

    #[test]
    fn a_429_waits_for_retry_after_and_a_network_error_backs_off_and_no_error_text_holds_the_token() {
        let limited = json!({"ok": false, "error_code": 429, "description": "Too Many Requests: retry after 0", "parameters": {"retry_after": 0}}).to_string();
        let ok = json!({"ok": true, "result": {"message_id": 3}}).to_string();
        let (address, seen) = crate::llm::fake::serve(vec![(429, limited.clone()), (429, limited), (200, ok)]);
        let mut ctx = project("tg429");
        ctx.cfg["bots"]["telegram"]["api_base"] = json!(address);
        let tg = Telegram::new(&ctx, TOKEN.to_string());
        assert_eq!(tg.send("1", "x", &[]).unwrap(), "3");
        assert_eq!(seen.lock().unwrap().len(), 3);
        assert_eq!(*tg.api.sleeps.lock().unwrap(), vec![0, 0], "retry_after 0 is honoured as 0 ms");
        // a long retry_after is read as seconds
        let slow = json!({"ok": false, "parameters": {"retry_after": 3}}).to_string();
        let (a2, _) = crate::llm::fake::serve(vec![(429, slow), (200, json!({"ok": true, "result": {"message_id": 1}}).to_string())]);
        let api = Api::new(&ctx, vec![], 5);
        let started = Instant::now();
        let probe = std::thread::spawn(move || api.post(&format!("{}/x", a2), &[], &Body::Json(json!({}))).map(|_| api.sleeps.lock().unwrap().clone()));
        let sleeps = probe.join().unwrap().unwrap();
        assert_eq!(sleeps, vec![3000]);
        assert!(started.elapsed() >= Duration::from_millis(2900));
        // nothing listens: every try fails on the network, the text names no token
        let mut dead = project("tgdead");
        dead.cfg["bots"]["telegram"]["api_base"] = json!("http://127.0.0.1:1");
        let tg = Telegram::new(&dead, TOKEN.to_string());
        let e = tg.send("1", "x", &[]).unwrap_err();
        assert!(!e.contains("AAFake") && !e.contains("123456789:"), "{}", e);
        assert_eq!(tg.api.sleeps.lock().unwrap().len(), 4, "five tries, four pauses");
        assert_eq!(*tg.api.sleeps.lock().unwrap(), vec![1, 2, 4, 8]);
    }

    #[test]
    fn long_polling_keeps_the_offset_and_a_stranger_gets_nothing() {
        let updates = json!({"ok": true, "result": [
            {"update_id": 10, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 1}, "text": "let me in"}},
            {"update_id": 11, "message": {"chat": {"id": -9, "type": "group"}, "from": {"id": 2}, "text": "hello group"}}]}).to_string();
        let (address, seen) = crate::llm::fake::serve(vec![(200, updates)]);
        let mut ctx = project("poll");
        ctx.cfg["bots"]["telegram"]["api_base"] = json!(address);
        ctx.cfg["bots"]["telegram"]["poll_secs"] = json!(0);
        let tg = Telegram::new(&ctx, TOKEN.to_string());
        let hub = Hub::new(&ctx, Arc::new(Mock::default()), vec![TOKEN.to_string()]);
        run_telegram(&ctx, &hub, &tg).unwrap();
        assert_eq!(read_state(&ctx)["telegram"]["offset"], json!(12));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "no sendMessage went out for a stranger or a group");
        assert!(seen[0].path.ends_with("/getUpdates") && seen[0].body["offset"] == 0 && seen[0].body["timeout"] == 0);
    }

    #[test]
    fn slack_posts_mrkdwn_buttons_and_edits_without_blocks() {
        let ok = json!({"ok": true, "ts": "1700.01"}).to_string();
        let (address, seen) = crate::llm::fake::serve(vec![(200, ok.clone()), (200, ok.clone()), (200, ok)]);
        let mut ctx = project("slack");
        ctx.cfg["bots"]["slack"] = json!({"api_base": address, "backoff_ms": 1});
        let sl = Slack::new(&ctx, "xoxb-1234567890-abcdefghijkl".to_string(), Some("xapp-1-A0123456789-abcdefgh".to_string()));
        assert_eq!(sl.send("D1", "**hi** [x](https://e.com)", &[]).unwrap(), "1700.01");
        sl.send("D1", "Allow?", &[Button { label: "Yes".into(), data: "q:t:0:0".into() }]).unwrap();
        sl.edit("D1", "1700.01", "done").unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen[0].path.ends_with("/chat.postMessage") && seen[0].body["text"] == "*hi* <https://e.com|x>");
        assert!(seen[0].headers.iter().any(|h| h.starts_with("authorization: bearer xoxb-")));
        assert_eq!(seen[1].body["blocks"][1]["elements"][0]["action_id"], "q:t:0:0");
        assert!(seen[2].path.ends_with("/chat.update") && seen[2].body["blocks"] == json!([]));
    }

    #[test]
    fn setup_state_and_save_hold_no_token_and_refuse_a_bad_env_name() {
        let mut ctx = project("state");
        std::env::set_var("PENELOPE_TEST_BOT_TOKEN", TOKEN);
        save(&mut ctx, &json!({"telegram": {"enabled": true, "max_file_mb": 5, "token_env": "PENELOPE_TEST_BOT_TOKEN"}})).unwrap();
        let s = state(&ctx);
        assert_eq!(s["telegram"]["token"], "environment");
        assert_eq!(s["telegram"]["max_file_mb"], 5);
        assert!(!s.to_string().contains("AAFake"), "{}", s);
        assert!(save(&mut ctx, &json!({"telegram": {"token_env": "BAD NAME;rm"}})).is_err());
        assert!(save(&mut ctx, &json!({"slack": {"max_file_mb": 500}})).is_err());
        let code = start_pairing(&ctx, "telegram");
        assert!(!s.to_string().contains(&code) && !state(&ctx).to_string().contains(&code), "the code is not part of the state for a screen");
        let saved = std::fs::read_to_string(ctx.root.join("config.json")).unwrap();
        assert!(!saved.contains("AAFake") && saved.contains("PENELOPE_TEST_BOT_TOKEN"), "the config holds the name of the variable only: {}", saved);
        update_state(&ctx, |v| v["telegram"]["paired"] = json!([{"chat": "3", "name": "a"}]));
        save(&mut ctx, &json!({"unpair": {"kind": "telegram", "chat": "3"}})).unwrap();
        assert!(!is_paired(&ctx, "telegram", "3", "3"));
        std::env::remove_var("PENELOPE_TEST_BOT_TOKEN");
    }

    #[test]
    fn the_service_units_name_the_command_and_start_nothing() {
        let unit = systemd_unit("/usr/bin/penelope", "/work/p");
        assert!(unit.contains("ExecStart=\"/usr/bin/penelope\" bot run") && unit.contains("WorkingDirectory=/work/p") && unit.contains("Restart=on-failure"));
        assert!(!unit.contains("TOKEN"), "tokens come from the credential store");
        assert!(launchd_plist("/p", "/w").contains("<string>bot</string><string>run</string>"));
        assert!(task_xml("C:\\p.exe", "C:\\w").contains("<Arguments>bot run</Arguments>"));
        assert!(service_commands(true).iter().flatten().any(|a| a.contains("penelope-bot") || a == "PenelopeBot" || a.contains("load") || a == "enable"));
    }

    #[test]
    fn a_pid_file_of_another_program_counts_as_ended() {
        let root = std::env::temp_dir().join(format!("penelope-bot-pid-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let ctx = Ctx { root: root.clone(), cfg: json!({}) };
        write_pidfile(&ctx, "slack", std::process::id());
        assert_eq!(running_pid(&ctx, "slack"), Some(std::process::id() as u64));
        assert_eq!(running_pid(&ctx, "telegram"), None);
        std::fs::write(pidfile(&ctx, "slack"), format!("{} 1", std::process::id())).unwrap();
        assert_eq!(running_pid(&ctx, "slack"), None, "same number, other start time");
        assert_eq!(start_here(&ctx).unwrap(), Vec::<&str>::new(), "nothing is enabled");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_turn_runs_on_the_chat_engine_shows_progress_and_the_done_note() {
        let (address, _seen) = crate::llm::fake::serve(vec![(200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "The answer is **42**."}}],
                                                                      "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).to_string())]);
        std::env::set_var("PENELOPE_TEST_KEY_BOTS", "test-key-bots-0123456789");
        let mut ctx = project("turn");
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "gpt-x", "api_key_env": "PENELOPE_TEST_KEY_BOTS"});
        ctx.cfg["main"] = model.clone();
        ctx.cfg["weak"] = model;
        ctx.cfg["route"] = json!("fixed");
        let mock = Arc::new(Mock::default());
        let hub = Hub::new(&ctx, mock.clone(), vec![]);
        hub.handle(msg("11", "11", &start_pairing(&ctx, "telegram")));
        mock.sent.lock().unwrap().clear();
        let slot = hub.slot("11");
        hub.start_turn("11", &slot, None, "What is the answer?".to_string(), Vec::new());
        let started = Instant::now();
        while slot.busy.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let sent: Vec<String> = mock.sent.lock().unwrap().iter().map(|s| s.1.clone()).collect();
        assert_eq!(sent[0], "Working …", "{:?}", sent);
        assert!(sent.iter().any(|s| s.contains("42")), "{:?}", sent);
        assert!(mock.edits.lock().unwrap().iter().any(|e| e.1.starts_with("Done")), "{:?}", mock.edits.lock().unwrap());
        assert!(read_state(&ctx)["telegram"]["sessions"]["11"].is_string(), "the session id is kept for the next start");
    }

    #[test]
    fn report_reaches_each_paired_chat_of_a_switched_on_bot_only() {
        let ok = json!({"ok": true, "result": {"message_id": 1}}).to_string();
        let (address, seen) = crate::llm::fake::serve(vec![(200, ok.clone()), (200, ok)]);
        std::env::set_var("PENELOPE_TEST_REPORT_TOKEN", TOKEN);
        let mut ctx = project("report");
        ctx.cfg["bots"]["telegram"] = json!({"enabled": true, "api_base": address, "token_env": "PENELOPE_TEST_REPORT_TOKEN"});
        assert_eq!(report(&ctx, "no pairing yet"), 0);
        update_state(&ctx, |v| v["telegram"]["paired"] = json!([{"chat": "1", "name": "a"}, {"chat": "2", "name": "b"}]));
        let line = format!("Lauf fertig: {}\n{}", "x".repeat(400), "second line");
        assert_eq!(report(&ctx, &line), 2);
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            let sent = seen[0].body["text"].as_str().unwrap_or("");
            assert!(sent.chars().count() <= 300 && !sent.contains('\n'), "{}", sent);
        }
        ctx.cfg["bots"]["telegram"]["enabled"] = json!(false);
        assert_eq!(report(&ctx, "off"), 0, "a bot that is switched off sends nothing");
        std::env::remove_var("PENELOPE_TEST_REPORT_TOKEN");
    }

    #[test]
    fn the_task_file_of_windows_is_stored_as_utf_16() {
        let bytes = file_bytes(&task_xml("C:\\Jörg\\p.exe", "C:\\"));
        assert_eq!(bytes[..4], [0xFF, 0xFE, b'<', 0]);
        let units: Vec<u16> = bytes[2..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert!(String::from_utf16(&units).unwrap().contains("Jörg"));
        assert_eq!(file_bytes("[Unit]\n"), b"[Unit]\n");
    }

    #[test]
    fn report_without_a_token_is_zero_and_never_panics() {
        // Nothing switched on: no transport is built, so no stored credential can reach a network here.
        let mut ctx = project("report-none");
        ctx.cfg["bots"]["telegram"] = json!({"enabled": false, "token_env": "PENELOPE_TEST_NO_SUCH_VAR"});
        update_state(&ctx, |v| v["telegram"]["paired"] = json!([{"chat": "1", "name": "a"}]));
        assert_eq!(report(&ctx, "anything"), 0);
        assert_eq!(report(&project("report-empty"), ""), 0);
    }
}
