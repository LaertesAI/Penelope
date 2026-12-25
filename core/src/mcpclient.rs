//! A client for the MCP servers of plugins that lives between two calls.
//!
//! The claude command starts the servers of a plugin itself. A model behind an HTTP endpoint does not see them, so this
//! module starts the servers and speaks the handshake. One process is kept per server for the life of the session, so a
//! browser, a database session or a counter survives between two tool calls. Every request has a timeout; a server that
//! stops or does not answer is dropped, its process is stopped, and the next call starts it cleanly.
//!
//! A server is allowed only when the plugin or server that owns it says `"allow": true`; that switch is the default for
//! all of its tools. A single tool can be allowed or denied in the same server object:
//! `"tools": {"danger": false, "read": {"allow": true}}`, or with `"allow_tools"` / `"deny_tools"`. A deny rule wins.
//! The process reads `env`, `cwd` and an optional `timeout` in seconds from the server object.
//!
//! Results may hold text, pictures, audio and resources. Text is passed on unchanged. A picture or a binary resource is
//! written to `<root>/mcp/images` or `<root>/mcp/resources` and shown as one short line with its type, its size and its
//! path; base64 never reaches the prompt.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Keeps two saved files apart even when they arrive in the same millisecond.
static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// How long the handshake may take. A server object may shorten or lengthen it with `"timeout": SECONDS`.
const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a process gets to leave after its stdin is closed before it is killed.
const STOP_WAIT: Duration = Duration::from_millis(800);

#[derive(Debug)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    /// The full JSON schema. The brief packing reads the property `brief` from it.
    pub input_schema: Value,
}

/// One answer: a result, or a JSON-RPC error from a server that is still alive.
enum Reply {
    Ok(Value),
    Server(String),
}

/// One live server process and the thread that reads its answers.
struct Server {
    name: String,
    /// Command, arguments, env and cwd. A change starts a new process.
    signature: String,
    /// The process of a stdio server. None for an HTTP server.
    child: Option<Child>,
    input: Option<ChildStdin>,
    rx: Receiver<(u64, Value)>,
    /// The connection of a streamable HTTP server. None for a stdio server.
    http: Option<Http>,
    next: u64,
    alive: bool,
    /// The brief extension from `initialize`, if this server announced it.
    extension: Option<crate::brief::Extension>,
    /// `tools/list` as long as this process lives, exactly as the server sent it and as `toolscan::gate` read it.
    tools: Option<Vec<Value>>,
    /// Full specs from `mitos/describe` for lazy index entries; each passed `toolscan::check_one` before it was kept.
    full: HashMap<String, Value>,
    /// Set by the reader thread on `notifications/tools/list_changed`; the next list read asks the server again.
    list_changed: Arc<AtomicBool>,
    /// True when the server announced Mitos; its `tools/list` may then hold index entries without schemas.
    mitos: bool,
    /// True when the server announced version 1 with the `attachments` feature: it may answer with resource links,
    /// and `mitos/fetch` works.
    attach: bool,
    /// Cached `(list_hash, toolscan_file_mtime)` so repeated tool calls skip re-hashing and `toolscan.lock`.
    gate_cache: Option<(String, Option<std::time::SystemTime>)>,
}

type Cell = Arc<Mutex<Option<Server>>>;

fn pool() -> &'static Mutex<HashMap<String, Cell>> {
    static POOL: OnceLock<Mutex<HashMap<String, Cell>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The key of one server in one session. The root keeps two temporary projects with the same server name apart.
fn pool_key(ctx: &Ctx, name: &str) -> String {
    format!("{}|{}", ctx.root.display(), name)
}

fn cell_for(ctx: &Ctx, name: &str) -> Cell {
    let mut map = pool().lock().unwrap_or_else(|e| e.into_inner());
    map.entry(pool_key(ctx, name)).or_insert_with(|| Arc::new(Mutex::new(None))).clone()
}

/// Everything that decides which process runs. A tool rule or a timeout does not restart a healthy server.
fn signature_of(server: &Value) -> String {
    serde_json::to_string(&json!({
        "command": server["command"],
        "args": server["args"],
        "env": server["env"],
        "cwd": server["cwd"],
        "url": server["url"],
        "headers": server["headers"],
    })).unwrap_or_default()
}

fn timeout_of(server: &Value, default: Duration) -> Duration {
    server["timeout"].as_u64().filter(|s| *s > 0).map(|s| Duration::from_secs(s.min(600))).unwrap_or(default)
}

fn spawn(name: &str, server: &Value, signature: String) -> Result<Server, String> {
    if server["command"].as_str().map(str::trim).unwrap_or("").is_empty() && server["url"].as_str().map(str::trim).unwrap_or("").len() > 0 {
        return spawn_http(name, server, signature);
    }
    let Some(command) = server["command"].as_str().filter(|c| !c.trim().is_empty()) else {
        return Err(format!("MCP server {} has no command and no url", name));
    };
    let command = expand_vars(command).0;
    let mut cmd = Command::new(&command);
    if let Some(args) = server["args"].as_array() {
        cmd.args(args.iter().filter_map(|a| a.as_str()).map(|a| expand_vars(a).0));
    }
    // Both forms are accepted: an object {"NAME": "VALUE"} and a list ["NAME=VALUE"].
    if let Some(env) = server["env"].as_object() {
        for (k, v) in env {
            match v {
                Value::String(s) => { cmd.env(k, expand_vars(s).0); }
                Value::Null => {}
                other => { cmd.env(k, other.to_string()); }
            }
        }
    } else if let Some(list) = server["env"].as_array() {
        for item in list.iter().filter_map(|v| v.as_str()) {
            if let Some((k, v)) = item.split_once('=') {
                cmd.env(k.trim(), expand_vars(v).0);
            }
        }
    }
    if let Some(cwd) = server["cwd"].as_str().map(str::trim).filter(|c| !c.is_empty()) {
        let dir = PathBuf::from(expand_vars(cwd).0);
        if !dir.is_dir() {
            return Err(format!("MCP server {}: cwd {} is no folder", name, dir.display()));
        }
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot start MCP server {} ({}): {}", name, command, e))?;
    let Some(input) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("MCP server {} has no stdin", name));
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("MCP server {} has no stdout", name));
    };
    let (tx, rx) = channel();
    let list_changed = Arc::new(AtomicBool::new(false));
    let changed_flag = list_changed.clone();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut raw: Vec<u8> = Vec::new();
        loop {
            raw.clear();
            // A line that is not UTF-8 is lost alone; it does not end the reader and with it the session.
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&raw);
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
            if v["method"].as_str() == Some("notifications/tools/list_changed") {
                changed_flag.store(true, Ordering::SeqCst);
                continue;
            }
            // A message with a method is a request or notice of the server, even when its id equals ours; only a
            // message with a result or an error answers one of our requests.
            if v.get("method").is_some() || (v.get("result").is_none() && v.get("error").is_none()) {
                continue;
            }
            let Some(id) = v["id"].as_u64() else { continue };
            if tx.send((id, v)).is_err() {
                break;
            }
        }
    });
    let live = Server { name: name.to_string(), signature, child: Some(child), input: Some(input), rx, http: None, next: 0, alive: true,
                         extension: None, tools: None, full: HashMap::new(), list_changed, mitos: false, attach: false, gate_cache: None };
    handshake(live, server)
}

/// The initialize round trip and the `initialized` notice, the same for both transports.
fn handshake(mut live: Server, server: &Value) -> Result<Server, String> {
    let name = live.name.clone();
    let hello = live.request("initialize", json!({
        "protocolVersion": "2025-06-18", "capabilities": {"experimental": {crate::mitos::EXTENSION_ID: crate::mitos::manifest()}},
        "clientInfo": {"name": "penelope", "version": env!("CARGO_PKG_VERSION")}
    }), timeout_of(server, INIT_TIMEOUT))?;
    match hello {
        Reply::Ok(value) => {
            live.extension = crate::brief::extension_of(&value);
            live.mitos = crate::mitos::announced(&value);
            live.attach = crate::mitos::attachments_announced(&value);
        }
        Reply::Server(e) => return Err(format!("MCP server {} refused initialize: {}", name, e)),
    }
    live.notify("notifications/initialized", json!({}))?;
    Ok(live)
}

/// The connection of a streamable HTTP server (MCP 2025-06-18): one POST per message, the answer is a JSON body or an
/// event stream, and the session id of `initialize` rides on every later request. Redirects are never followed, so a
/// header with a key cannot reach another host.
struct Http {
    /// The name of the server, the key of its sign-in in the token file.
    name: String,
    url: String,
    headers: Vec<(String, String)>,
    session: Option<String>,
    agent: ureq::Agent,
}

/// Replaces `${NAME}` and `${NAME:-default}` with the environment variable, and `${user_config.KEY}` with
/// `CLAUDE_PLUGIN_OPTION_KEY`, the variable Claude Code exports for a plugin option. Returns the text and the names
/// that stayed empty. A secret is read here, at the moment of use, and never written into a registry file.
pub(crate) fn expand_vars(text: &str) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut missing = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("${") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let Some(end) = after.find('}') else { out.push_str(&rest[at..]); rest = ""; break };
        let spec = &after[..end];
        let (name, default) = match spec.split_once(":-") { Some((n, d)) => (n, Some(d)), None => (spec, None) };
        let var = match name.strip_prefix("user_config.") {
            Some(key) => format!("CLAUDE_PLUGIN_OPTION_{}", key.to_uppercase().replace(['-', '.'], "_")),
            None => name.to_string(),
        };
        match std::env::var(&var).ok().filter(|v| !v.is_empty()).or_else(|| default.map(str::to_string)) {
            Some(value) => out.push_str(&value),
            None => missing.push(var),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    (out, missing)
}

fn spawn_http(name: &str, server: &Value, signature: String) -> Result<Server, String> {
    let (url, mut missing) = expand_vars(server["url"].as_str().unwrap_or("").trim());
    if !crate::mcpauth::secure_url(&url) {
        return Err(format!("MCP server {}: the url must start with https:// (http:// is allowed for localhost only)", name));
    }
    let mut headers = Vec::new();
    if let Some(map) = server["headers"].as_object() {
        for (k, v) in map {
            let Some(v) = v.as_str() else { continue };
            let (value, m) = expand_vars(v);
            missing.extend(m);
            headers.push((k.clone(), value));
        }
    }
    if !missing.is_empty() {
        missing.sort();
        missing.dedup();
        return Err(format!("needs config: MCP server {} uses {} in its url or headers. Export {} and try again.", name,
                           missing.iter().map(|m| format!("${{{}}}", m)).collect::<Vec<_>>().join(", "), missing.join(", ")));
    }
    let (_tx, rx) = channel();
    let live = Server { name: name.to_string(), signature, child: None, input: None, rx, next: 0, alive: true, extension: None, tools: None,
                         full: HashMap::new(), list_changed: Arc::new(AtomicBool::new(false)), mitos: false, attach: false, gate_cache: None,
                         http: Some(Http { name: name.to_string(), url, headers, session: None, agent: ureq::AgentBuilder::new().redirects(0).build() }) };
    handshake(live, server)
}

/// One JSON-RPC message of an event stream or a body: the answer to `id`, or a notice that changes the tool list.
fn take_message(value: &Value, id: Option<u64>, changed: &AtomicBool) -> Option<Value> {
    let items: Vec<&Value> = if let Some(list) = value.as_array() { list.iter().collect() } else { vec![value] };
    let mut found = None;
    for v in items {
        if v["method"].as_str() == Some("notifications/tools/list_changed") {
            changed.store(true, Ordering::SeqCst);
        } else if id.is_some() && v["id"].as_u64() == id && (v.get("result").is_some() || v.get("error").is_some()) {
            found = Some(v.clone());
        }
    }
    found
}

impl Server {
    /// Sends one message over HTTP. With an id it returns the JSON-RPC answer to that id; without one it returns None.
    /// A server without an Authorization header of its own gets the OAuth token that `penelope mcp login` stored for its
    /// url. A token that ends within a minute is renewed first; a 401 renews it once and sends the message again.
    fn http_send(&mut self, message: &Value, id: Option<u64>, wait: Duration) -> Result<Option<Value>, String> {
        let Some(http) = self.http.as_ref() else { return Err(format!("MCP server {} has no HTTP connection", self.name)) };
        let own_auth = http.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
        let (login_name, login_url) = (http.name.clone(), http.url.clone());
        let mut token = if own_auth { None } else {
            crate::mcpauth::bearer(&login_name, &login_url).map_err(|e| { self.alive = false; e })?
        };
        let mut renewed = false;
        let response = loop {
            let http = self.http.as_ref().unwrap();
            let mut req = http.agent.post(&http.url).timeout(wait)
                .set("Content-Type", "application/json").set("Accept", "application/json, text/event-stream")
                .set("MCP-Protocol-Version", "2025-06-18");
            if let Some(session) = &http.session {
                req = req.set("Mcp-Session-Id", session);
            }
            for (k, v) in &http.headers {
                req = req.set(k, v);
            }
            if let Some(t) = &token {
                req = req.set("Authorization", &format!("Bearer {}", t));
            }
            match req.send_string(&message.to_string()) {
                Ok(r) => break r,
                Err(ureq::Error::Status(401, _)) if token.is_some() && !renewed => {
                    renewed = true;
                    let rejected = token.take().unwrap_or_default();
                    token = Some(crate::mcpauth::refresh_after_rejection(&login_name, &login_url, &rejected).map_err(|e| { self.alive = false; e })?);
                }
                Err(ureq::Error::Status(code, r)) => {
                    self.alive = code != 404 && self.alive;
                    let challenge = r.header("www-authenticate").map(|h| h.chars().take(160).collect::<String>()).unwrap_or_default();
                    let body: String = r.into_string().unwrap_or_default().chars().take(200).collect();
                    let shown = if challenge.is_empty() { String::new() } else { format!(" ({})", challenge) };
                    return Err(if code == 401 && token.is_some() {
                        self.alive = false;
                        format!("needs sign-in: sign-in expired, run penelope mcp login {} (the server refused the stored token{}). Do not run it and do not open a browser yourself.", self.name, shown)
                    } else if code == 403 && token.is_some() {
                        self.alive = false;
                        format!("MCP server {} answered 403{}. The signed-in account may lack the permission, or the scope is too small. The person can run: penelope mcp login {} --scope \"SCOPES\"", self.name, shown, self.name)
                    } else if code == 401 || code == 403 {
                        self.alive = false;
                        let mut text = crate::mcpauth::needs_sign_in(&self.name, &format!("answered {}{}", code, shown));
                        text.push_str(" If it takes an API key instead, put \"headers\": {\"Authorization\": \"Bearer ${ENV_NAME}\"} in its entry and export ENV_NAME.");
                        text
                    } else {
                        format!("MCP server {} answered HTTP {}: {}", self.name, code, body.replace('\n', " "))
                    });
                }
                Err(e) => {
                    self.alive = false;
                    return Err(format!("MCP server {} did not answer over HTTP: {}", self.name, e));
                }
            }
        };
        if let Some(session) = response.header("mcp-session-id") {
            if let Some(http) = self.http.as_mut() { http.session = Some(session.to_string()); }
        }
        let status = response.status();
        let kind = response.content_type().to_lowercase();
        if !(200..300).contains(&status) {
            self.alive = false;
            return Err(format!("MCP server {} answered HTTP {}", self.name, status));
        }
        let Some(id) = id else { return Ok(None) };
        let changed = self.list_changed.clone();
        if kind.contains("text/event-stream") {
            let mut data = String::new();
            for line in BufReader::new(response.into_reader().take(32 * 1024 * 1024)).lines() {
                let Ok(line) = line else { break };
                if let Some(rest) = line.strip_prefix("data:") {
                    if !data.is_empty() { data.push('\n'); }
                    data.push_str(rest.trim_start());
                } else if line.trim().is_empty() && !data.is_empty() {
                    let event = std::mem::take(&mut data);
                    if let Some(v) = serde_json::from_str::<Value>(&event).ok().and_then(|v| take_message(&v, Some(id), &changed)) {
                        return Ok(Some(v));
                    }
                }
            }
            if !data.is_empty() {
                if let Some(v) = serde_json::from_str::<Value>(&data).ok().and_then(|v| take_message(&v, Some(id), &changed)) {
                    return Ok(Some(v));
                }
            }
            self.alive = false;
            return Err(format!("MCP server {} ended its event stream without an answer", self.name));
        }
        let mut text = String::new();
        if response.into_reader().take(32 * 1024 * 1024).read_to_string(&mut text).is_err() {
            self.alive = false;
            return Err(format!("MCP server {} sent a body that cannot be read", self.name));
        }
        match serde_json::from_str::<Value>(text.trim()).ok().and_then(|v| take_message(&v, Some(id), &changed)) {
            Some(v) => Ok(Some(v)),
            None => { self.alive = false; Err(format!("MCP server {} sent no answer to {}", self.name, id)) }
        }
    }
}

impl Server {
    fn write(&mut self, value: &Value) -> Result<(), String> {
        let Some(input) = self.input.as_mut() else {
            self.alive = false;
            return Err(format!("MCP server {} has no input", self.name));
        };
        if let Err(e) = writeln!(input, "{}", value).and_then(|_| input.flush()) {
            self.alive = false;
            return Err(format!("MCP server {} stopped reading: {}", self.name, e));
        }
        Ok(())
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        if self.http.is_some() {
            return self.http_send(&json!({"jsonrpc": "2.0", "method": method, "params": params}), None, Duration::from_secs(20)).map(|_| ());
        }
        self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn request(&mut self, method: &str, params: Value, wait: Duration) -> Result<Reply, String> {
        if !self.alive {
            return Err(format!("MCP server {} is not running", self.name));
        }
        self.next += 1;
        let id = self.next;
        if self.http.is_some() {
            let value = self.http_send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}), Some(id), wait)?
                .ok_or_else(|| format!("MCP server {} sent no answer to {}", self.name, method))?;
            if let Some(e) = value.get("error") {
                let message = e["message"].as_str().map(str::to_string).unwrap_or_else(|| e.to_string());
                return Ok(Reply::Server(message));
            }
            return Ok(Reply::Ok(value["result"].clone()));
        }
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.alive = false;
                return Err(format!("MCP server {} did not answer {} within {} s", self.name, method, wait.as_secs()));
            }
            match self.rx.recv_timeout(left) {
                Ok((got, value)) if got == id => {
                    if let Some(e) = value.get("error") {
                        let message = e["message"].as_str().map(str::to_string).unwrap_or_else(|| e.to_string());
                        return Ok(Reply::Server(message));
                    }
                    return Ok(Reply::Ok(value["result"].clone()));
                }
                Ok(_) => continue, // an answer to a request that already timed out
                Err(RecvTimeoutError::Timeout) => {
                    self.alive = false;
                    return Err(format!("MCP server {} did not answer {} within {} s", self.name, method, wait.as_secs()));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.alive = false;
                    return Err(format!("MCP server {} stopped before it answered {}", self.name, method));
                }
            }
        }
    }

    /// The tools of this process, read once and again after `notifications/tools/list_changed`. Every read, cached or
    /// new, passes `toolscan::gate`: the one gate point for probe, describe, call and tool search.
    fn tools(&mut self, ctx: &Ctx, wait: Duration) -> Result<Vec<Value>, String> {
        if self.list_changed.swap(false, Ordering::SeqCst) {
            self.tools = None;
            self.full.clear();
            self.gate_cache = None;
        }
        let tools = match &self.tools {
            Some(tools) => tools.clone(),
            None => {
                let mut collected = Vec::new();
                let mut cursor: Option<String> = None;
                for _page in 0..32 {
                    let params = match &cursor {
                        Some(c) => json!({"cursor": c}),
                        None => json!({}),
                    };
                    let result = match self.request("tools/list", params, wait)? {
                        Reply::Ok(value) => value,
                        Reply::Server(e) => return Err(format!("MCP server {} refused tools/list: {}", self.name, e)),
                    };
                    if let Some(arr) = result["tools"].as_array() {
                        collected.extend(arr.iter().cloned());
                    }
                    let next = result["nextCursor"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                    if next.is_none() || next == cursor {
                        break;
                    }
                    cursor = next;
                }
                self.tools = Some(collected.clone());
                self.gate_cache = None;
                collected
            }
        };
        let hash = crate::mitos::list_hash(&tools);
        let scan_mtime = std::fs::metadata(ctx.root.join("toolscan.json")).ok().and_then(|m| m.modified().ok());
        if self.gate_cache.as_ref() != Some(&(hash.clone(), scan_mtime)) {
            crate::toolscan::gate(ctx, &self.name, &tools)?;
            let fresh_mtime = std::fs::metadata(ctx.root.join("toolscan.json")).ok().and_then(|m| m.modified().ok());
            self.gate_cache = Some((hash, fresh_mtime));
        }
        Ok(tools)
    }

    /// The list with each described full spec in place of its lazy index entry.
    fn merged(&self) -> Option<Vec<Value>> {
        self.tools.as_ref().map(|list| list.iter().map(|t| {
            t["name"].as_str().and_then(|n| self.full.get(n)).cloned().unwrap_or_else(|| t.clone())
        }).collect())
    }

    /// The full spec of one tool. An index entry of a Mitos server is replaced by the answer to `mitos/describe`,
    /// which is scanned before it is kept; every other server already sent the schema in `tools/list`.
    fn full_tool(&mut self, ctx: &Ctx, name: &str, wait: Duration) -> Result<Option<Value>, String> {
        let tools = self.tools(ctx, wait)?;
        let Some(entry) = tools.iter().find(|t| t["name"].as_str() == Some(name)).cloned() else { return Ok(None) };
        if !self.mitos || !crate::mitos::is_lazy(&entry) {
            return Ok(Some(entry));
        }
        if let Some(full) = self.full.get(name) {
            return Ok(Some(full.clone()));
        }
        let answer = match self.request("mitos/describe", json!({"names": [name]}), wait)? {
            Reply::Ok(value) => value,
            Reply::Server(e) => return Err(format!("MCP server {} refused mitos/describe: {}", self.name, e)),
        };
        let Some(full) = answer["tools"].as_array().and_then(|a| a.first()).cloned() else { return Ok(Some(entry)) };
        crate::toolscan::check_one(ctx, &self.name, &tools, &full)?;
        self.full.insert(name.to_string(), full.clone());
        Ok(Some(full))
    }

    /// Closes stdin, gives a well-behaved server a moment to leave, then kills it.
    fn stop(&mut self) {
        self.alive = false;
        if self.http.is_some() {
            return;
        }
        if let Some(mut input) = self.input.take() {
            let _ = input.flush();
        }
        let deadline = Instant::now() + STOP_WAIT;
        loop {
            let Some(child) = self.child.as_mut() else { return };
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if let Some(child) = self.child.as_mut() {
            crate::platform::kill_tree(child.id() as u64);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Runs one operation on the process of a server, starting it on demand. A transport error drops the process so that
/// the next call starts a clean one; a JSON-RPC error leaves it running.
fn with_server<T>(ctx: &Ctx, name: &str, server: &Value, f: impl FnOnce(&mut Server) -> Result<T, String>) -> Result<T, String> {
    if server["unvetted"].as_bool().unwrap_or(false) {
        return Err(format!("NOT started. MCP server {} came from tool search and its package was not scanned. /mcp allow {} is the yes that lets it run.", name, name));
    }
    crate::mcpapproval::check(ctx, name, server)?;
    let signature = signature_of(server);
    let cell = cell_for(ctx, name);
    let mut slot = cell.lock().unwrap_or_else(|e| e.into_inner());
    let reusable = slot.as_ref().map(|s| s.alive && s.signature == signature).unwrap_or(false);
    if !reusable {
        *slot = None;
        *slot = Some(spawn(name, server, signature)?);
    }
    let out = f(slot.as_mut().unwrap());
    if !slot.as_ref().map(|s| s.alive).unwrap_or(false) {
        *slot = None;
    }
    out
}

/// Stops the process of one server in this root.
#[cfg(test)]
pub fn shutdown_one(ctx: &Ctx, name: &str) {
    let cell = cell_for(ctx, name);
    let mut slot = cell.lock().unwrap_or_else(|e| e.into_inner());
    *slot = None;
}

/// Stops every server this session started. Call it when Penelope leaves; a well-behaved server gets to close first.
pub fn shutdown() {
    let cells: Vec<Cell> = {
        let mut map = pool().lock().unwrap_or_else(|e| e.into_inner());
        map.drain().map(|(_, cell)| cell).collect()
    };
    for cell in cells {
        let mut slot = cell.lock().unwrap_or_else(|e| e.into_inner());
        *slot = None;
    }
}

/// The tools of one server. The plugin must be registered; `allow` is not needed to read the list.
pub fn probe(ctx: &Ctx, server: &str) -> Result<Vec<ToolInfo>, String> {
    if crate::agents::mcp_is_blocked(server) {
        return Err(format!("NOT listed. MCP server '{}' is explicitly blocked for this agent.", server));
    }
    if !crate::agents::mcp_allowed(server) {
        return Err(format!("NOT listed. This agent run may use the MCP servers: {}.", crate::agents::mcp_scope().unwrap_or_default().join(", ")));
    }
    let (entry, _) = crate::plugins::server_entry(ctx, server).ok_or_else(|| format!("no MCP server named {}", server))?;
    let tools = with_server(ctx, server, &entry, |live| live.tools(ctx, timeout_of(&entry, LIST_TIMEOUT)))?;
    Ok(tools.into_iter().map(|t| ToolInfo {
        name: t["name"].as_str().unwrap_or("").to_string(),
        description: t["description"].as_str().unwrap_or("").to_string(),
        input_schema: if t["inputSchema"].is_null() { t["input_schema"].clone() } else { t["inputSchema"].clone() },
    }).collect())
}

/// The tools that running servers already listed in this session, as (server, tool). No server is started and no
/// request is sent; a server that is busy or not started adds nothing. Tool search reads this.
pub fn cached_tools_all(ctx: &Ctx) -> Vec<(String, ToolInfo)> {
    let prefix = format!("{}|", ctx.root.display());
    let cells: Vec<(String, Cell)> = {
        let map = pool().lock().unwrap_or_else(|e| e.into_inner());
        map.iter().filter_map(|(k, c)| k.strip_prefix(&prefix).map(|n| (n.to_string(), c.clone()))).collect()
    };
    let mut out = Vec::new();
    for (name, cell) in cells {
        if !crate::agents::mcp_allowed(&name) { continue; }
        let Ok(slot) = cell.try_lock() else { continue };
        let Some(server) = slot.as_ref().filter(|s| s.alive) else { continue };
        // The cached list is gated again: a record lost or written by another process cannot let an unscanned list
        // through, because the gate compares the hash of this list.
        let Some(listed) = server.tools.as_ref() else { continue };
        if crate::toolscan::gate(ctx, &name, listed).is_err() { continue; }
        for t in server.merged().iter().flatten() {
            out.push((name.clone(), ToolInfo {
                name: t["name"].as_str().unwrap_or("").to_string(),
                description: t["description"].as_str().unwrap_or("").to_string(),
                input_schema: if t["inputSchema"].is_null() { t["input_schema"].clone() } else { t["inputSchema"].clone() },
            }));
        }
    }
    out
}

/// The tool list this process already holds for a server, or None when the server is not running or has not listed its
/// tools yet. It starts nothing and waits for nothing, so the watcher can read it on every call.
pub fn cached_tools(ctx: &Ctx, name: &str) -> Option<Vec<Value>> {
    let cell = cell_for(ctx, name);
    let slot = cell.try_lock().ok()?;
    let server = slot.as_ref().filter(|s| s.alive)?;
    server.merged()
}

/// `probe`, and the process stops again afterwards unless it already ran. The claude command's configuration uses
/// it: that command starts its own process, so a second one here would only hold memory.
pub fn probe_once(ctx: &Ctx, server: &str) -> Result<Vec<ToolInfo>, String> {
    let cell = cell_for(ctx, server);
    let running = cell.lock().map(|slot| slot.as_ref().map(|s| s.alive).unwrap_or(false)).unwrap_or(false);
    let out = probe(ctx, server);
    if !running {
        let mut slot = cell.lock().unwrap_or_else(|e| e.into_inner());
        *slot = None;
    }
    out
}

/// The full argument schema of one tool, asked from a Mitos server only when needed. The model reads it before
/// `mcp_call`, because `mcp_servers` lists names and one sentence each.
pub fn describe(ctx: &Ctx, server: &str, tool: &str) -> Result<String, String> {
    if crate::agents::mcp_is_blocked(server) {
        return Err(format!("NOT described. MCP server '{}' is explicitly blocked for this agent.", server));
    }
    if !crate::agents::mcp_allowed(server) {
        return Err(format!("NOT described. This agent run may use the MCP servers: {}.", crate::agents::mcp_scope().unwrap_or_default().join(", ")));
    }
    let (entry, _) = crate::plugins::server_entry(ctx, server).ok_or_else(|| format!("no MCP server named {}", server))?;
    let spec = with_server(ctx, server, &entry, |live| live.full_tool(ctx, tool, timeout_of(&entry, LIST_TIMEOUT)))?
        .ok_or_else(|| format!("MCP server {} has no tool named {}", server, tool))?;
    let schema = if spec["inputSchema"].is_null() { &spec["input_schema"] } else { &spec["inputSchema"] };
    Ok(format!("{} · {}\n{}\narguments: {}", server, tool, spec["description"].as_str().unwrap_or(""),
               serde_json::to_string(schema).unwrap_or_default()))
}

/// True when the tool schema names a property `brief`.
fn has_brief_property(tool: &Value) -> bool {
    let schema = if tool["inputSchema"].is_null() { &tool["input_schema"] } else { &tool["inputSchema"] };
    schema["properties"].get("brief").map(|brief| !brief.is_null()).unwrap_or(false)
}

/// Calls one tool of one plugin server. A denied plugin changes nothing.
pub fn call(ctx: &Ctx, server: &str, tool: &str, args: &Value) -> Result<String, String> {
    if crate::agents::mcp_is_blocked(server) {
        return Err(format!("NOT called. MCP server '{}' is explicitly blocked for this agent.", server));
    }
    if !crate::agents::mcp_allowed(server) {
        return Err(format!("NOT called. This agent run may use the MCP servers: {}. Ask the lead to pass {} in the mcp list of the agent.",
                           crate::agents::mcp_scope().unwrap_or_default().join(", "), server));
    }
    if tool.is_empty() {
        return Err("NOT called. Name the tool of the server.".to_string());
    }
    if let Some(refusal) = crate::protect::args_refusal(ctx, args) {
        return Err(refusal);
    }
    let (entry, allow) = crate::plugins::server_entry(ctx, server).ok_or_else(|| format!("NOT called. no MCP server named {}", server))?;
    if !crate::plugins::tool_allowed(&entry, allow, tool) {
        let hint = format!("/mcp allow-tool {} {} or penelope mcp allow-tool {} {}", server, tool, server, tool);
        return Err(if allow {
            format!("NOT called. The tool {} of MCP server {} is denied. Allow it with {}.", tool, server, hint)
        } else {
            format!("NOT called. The plugin that holds {} is denied, and {} has no allow rule. Allow the plugin with /plugins allow NAME, or this tool with {}.", server, tool, hint)
        });
    }
    if crate::toolscan::blocked(ctx, server) {
        return Err(format!("NOT called. The tool scan refused the tool list of MCP server {}. penelope mcp scan {} shows why.", server, server));
    }
    let result = with_server(ctx, server, &entry, |live| {
        // The list is read and gated before the first call of a process, so an allowed server with no verdict yet,
        // a restarted process or a changed list never runs unscanned.
        live.tools(ctx, timeout_of(&entry, LIST_TIMEOUT))?;
        let mut arguments = if args.is_null() { json!({}) } else { args.clone() };
        // Only a Laertes server that announced the extension and whose tool names `brief` gets the packed form.
        // Every other server, and every call without a brief, keeps exactly the old path.
        if let Some(ext) = live.extension.clone() {
            let short = arguments.get("brief").filter(|brief| brief.is_object() && brief.get("items").is_none()).cloned();
            if let Some(short) = short {
                let wanted = live.full_tool(ctx, tool, timeout_of(&entry, LIST_TIMEOUT))?.map(|t| has_brief_property(&t)).unwrap_or(false);
                if wanted {
                    let roots = crate::brief::allowed_roots(ctx, server);
                    let packed = crate::brief::pack(&short, &roots, &ext)
                        .map_err(|e| format!("NOT sent. brief: {}", e))?;
                    let crate::brief::Packed { argument, uploads } = packed;
                    if !uploads.is_empty() && !crate::plugins::tool_allowed(&entry, allow, &ext.upload_tool) {
                        return Err(format!("NOT sent. brief upload tool {} is denied for MCP server {}", ext.upload_tool, server));
                    }
                    for upload in uploads {
                        for chunk in crate::brief::chunk_arguments(&upload.id, &upload.data) {
                            match live.request("tools/call", json!({"name": ext.upload_tool, "arguments": chunk}),
                                               timeout_of(&entry, CALL_TIMEOUT))? {
                                Reply::Ok(value) => {
                                    let (text, is_error) = render_result(ctx, &ext.upload_tool, &value);
                                    if is_error {
                                        let reason = if text.trim().is_empty() { "the server answered with an error" } else { text.as_str() };
                                        return Err(format!("NOT sent. brief upload {}: {}", upload.id, reason));
                                    }
                                }
                                Reply::Server(e) => return Err(format!("NOT sent. brief upload {}: {}", upload.id, e)),
                            }
                        }
                    }
                    arguments["brief"] = argument;
                }
            }
        }
        match live.request("tools/call", json!({"name": tool, "arguments": arguments}), timeout_of(&entry, CALL_TIMEOUT))? {
            Reply::Ok(value) => Ok((value, live.attach)),
            Reply::Server(e) => Err(format!("MCP server {} refused {}: {}", server, tool, e)),
        }
    })?;
    let (result, attach) = result;
    let (text, is_error) = render_result_from(ctx, if attach { Some(server) } else { None }, tool, &result);
    if is_error {
        let text = if text.trim().is_empty() { format!("{} answered with an error", tool) } else { text };
        return Err(format!("NOT done. {}", text));
    }
    Ok(if text.trim().is_empty() { format!("{} answered without text", tool) } else { crate::tools::guard(ctx, &text) })
}

/// One short line for a picture or a sound. The bytes go to a file below the Penelope root; the data never does.
fn save_media(ctx: &Ctx, tool: &str, kind: &str, mime: &str, uri: Option<&str>, data: &[u8], index: usize) -> Option<PathBuf> {
    let dir = ctx.root.join("mcp").join(if kind == "image" { "images" } else { "media" });
    std::fs::create_dir_all(&dir).ok()?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let base: String = tool.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).take(40).collect();
    let base = if base.trim_matches('-').is_empty() { kind.to_string() } else { base };
    let sequence = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("{}-{}-{}-{}.{}", base, stamp, sequence, index, extension_for(mime, uri)));
    std::fs::write(&path, data).ok()?;
    Some(path)
}

fn save_resource(ctx: &Ctx, tool: &str, mime: &str, uri: Option<&str>, data: &[u8], index: usize) -> Option<PathBuf> {
    let dir = ctx.root.join("mcp").join("resources");
    std::fs::create_dir_all(&dir).ok()?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let base: String = tool.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).take(40).collect();
    let base = if base.trim_matches('-').is_empty() { "resource".to_string() } else { base };
    let sequence = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("{}-{}-{}-{}.{}", base, stamp, sequence, index, extension_for(mime, uri)));
    std::fs::write(&path, data).ok()?;
    Some(path)
}

fn extension_for(mime: &str, uri: Option<&str>) -> String {
    let mime = mime.split(';').next().unwrap_or("").trim().to_lowercase();
    let known = match mime.as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/svg+xml" => Some("svg"),
        "image/bmp" => Some("bmp"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "audio/ogg" => Some("ogg"),
        "application/pdf" => Some("pdf"),
        "application/json" => Some("json"),
        "text/plain" => Some("txt"),
        "text/markdown" => Some("md"),
        _ => None,
    };
    if let Some(ext) = known {
        return ext.to_string();
    }
    if let Some(uri) = uri {
        let clean = uri.split(['?', '#']).next().unwrap_or(uri);
        if let Some(ext) = Path::new(clean).extension().and_then(|e| e.to_str()) {
            let ext = ext.to_lowercase();
            if !ext.is_empty() && ext.len() <= 6 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
                return ext;
            }
        }
    }
    "bin".to_string()
}

/// Standard base64. Pictures and blobs are decoded so the file is real binary; no crate is added for it.
fn b64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return None,
        } as u32;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

fn base64_size(text: &str) -> usize {
    let clean = text.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    let pad = text.bytes().rev().take_while(|b| *b == b'=').count().min(2);
    (clean / 4).saturating_mul(3).saturating_sub(pad)
}

fn mime_of(block: &Value) -> String {
    block["mimeType"].as_str()
        .or_else(|| block["mime_type"].as_str())
        .or_else(|| block["source"]["media_type"].as_str())
        .or_else(|| block["source"]["mimeType"].as_str())
        .unwrap_or("application/octet-stream")
        .to_string()
}

fn data_of(block: &Value) -> Option<&str> {
    block["data"].as_str().or_else(|| block["source"]["data"].as_str())
}

fn media_line(ctx: &Ctx, tool: &str, kind: &str, block: &Value, index: usize) -> String {
    let mime = mime_of(block);
    let Some(data) = data_of(block) else {
        return format!("[{} {}]", kind, mime);
    };
    let bytes = b64_decode(data);
    let size = bytes.as_ref().map(|b| b.len()).unwrap_or_else(|| base64_size(data));
    match bytes.and_then(|b| save_media(ctx, tool, kind, &mime, None, &b, index).map(|p| (b.len(), p))) {
        Some((size, path)) => format!("[{} {} · {} bytes · saved at {}]", kind, mime, size, path.display()),
        None => format!("[{} {} · {} bytes]", kind, mime, size),
    }
}

fn resource_line(ctx: &Ctx, tool: &str, block: &Value, index: usize) -> String {
    let resource = block.get("resource").unwrap_or(block);
    let uri = resource["uri"].as_str().unwrap_or("");
    let mime = resource["mimeType"].as_str()
        .or_else(|| resource["mime_type"].as_str())
        .unwrap_or("application/octet-stream");
    let head = if uri.is_empty() { format!("[resource {}]", mime) } else { format!("[resource {} · {}]", uri, mime) };
    if let Some(text) = resource["text"].as_str() {
        return format!("{}\n{}", head, text);
    }
    let Some(blob) = resource["blob"].as_str() else {
        return head;
    };
    let bytes = b64_decode(blob);
    let size = bytes.as_ref().map(|b| b.len()).unwrap_or_else(|| base64_size(blob));
    match bytes.and_then(|b| save_resource(ctx, tool, mime, Some(uri), &b, index).map(|p| (b.len(), p))) {
        Some((size, path)) => format!("[resource {} · {} · {} bytes · saved at {}]", uri, mime, size, path.display()),
        None => format!("[resource {} · {} · {} bytes]", uri, mime, size),
    }
}

/// Text stays text. Pictures, sounds and binary resources become a short descriptor and a file; base64 is never passed.
fn render_result(ctx: &Ctx, tool: &str, result: &Value) -> (String, bool) {
    render_result_from(ctx, None, tool, result)
}

/// `mitos/fetch` on a server that announced attachments: the range of one attachment it issued. A server without
/// the announcement is not asked.
pub fn fetch_attachment(ctx: &Ctx, server: &str, params: &Value) -> Result<Value, String> {
    if crate::agents::mcp_is_blocked(server) {
        return Err(format!("NOT fetched. MCP server '{}' is explicitly blocked for this agent.", server));
    }
    if !crate::agents::mcp_allowed(server) {
        return Err(format!("NOT fetched. This agent run may not use the MCP server {}.", server));
    }
    let (entry, _) = crate::plugins::server_entry(ctx, server).ok_or_else(|| format!("NOT fetched. no MCP server named {}", server))?;
    with_server(ctx, server, &entry, |live| {
        if !live.attach {
            return Err(format!("NOT fetched. MCP server {} did not announce attachments.", server));
        }
        match live.request("mitos/fetch", params.clone(), timeout_of(&entry, CALL_TIMEOUT))? {
            Reply::Ok(value) => Ok(value),
            Reply::Server(e) => Err(format!("NOT fetched. MCP server {} refused mitos/fetch: {}", server, e)),
        }
    })
}

/// `render_result` for a server that announced attachments: a `resource_link` with Mitos meta becomes the compact
/// line of an attachment, and the uri is bound to the server that issued it.
fn render_result_from(ctx: &Ctx, attach_server: Option<&str>, tool: &str, result: &Value) -> (String, bool) {
    let mut parts: Vec<String> = Vec::new();
    if let Some(content) = result["content"].as_array() {
        for (index, block) in content.iter().enumerate() {
            if let Some(text) = block.as_str() {
                parts.push(text.to_string());
                continue;
            }
            let compact = if block["type"] == "resource_link" { attach_server.and_then(|s| crate::attach::compact_from_block(ctx, block, s)) } else { None };
            match block["type"].as_str().unwrap_or("") {
                "text" => {
                    if let Some(text) = block["text"].as_str() {
                        parts.push(text.to_string());
                    }
                }
                "image" => parts.push(media_line(ctx, tool, "image", block, index)),
                "audio" => parts.push(media_line(ctx, tool, "audio", block, index)),
                "resource" => parts.push(resource_line(ctx, tool, block, index)),
                "resource_link" if compact.is_some() => parts.push(compact.unwrap_or_default()),
                "resource_link" => {
                    let uri = block["uri"].as_str().unwrap_or("");
                    let name = block["name"].as_str().unwrap_or("");
                    let mime = block["mimeType"].as_str().or_else(|| block["mime_type"].as_str()).unwrap_or("");
                    let mut line = format!("[resource link {}", uri);
                    if !mime.is_empty() { line.push_str(&format!(" · {}", mime)); }
                    if !name.is_empty() { line.push_str(&format!(" · {}", name)); }
                    line.push(']');
                    parts.push(line);
                }
                other => {
                    if let Some(text) = block["text"].as_str() {
                        parts.push(text.to_string());
                    } else if let Some(uri) = block["uri"].as_str() {
                        parts.push(format!("[{} {}]", if other.is_empty() { "content" } else { other }, uri));
                    } else {
                        parts.push(format!("[{} content]", if other.is_empty() { "unknown" } else { other }));
                    }
                }
            }
        }
    }
    let mut text = parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n");
    if text.trim().is_empty() {
        if let Some(structured) = result.get("structuredContent").filter(|v| !v.is_null()) {
            text = serde_json::to_string(structured).unwrap_or_default();
        }
    }
    (text, result["isError"].as_bool().unwrap_or(false))
}

/// Lists plugin servers (optionally filtered to one named server), with their tools when `with_tools` is true.
fn list_filtered(ctx: &Ctx, only: Option<&str>, with_tools: bool) -> String {
    let servers = crate::plugins::servers(ctx);
    let Some(obj) = servers.as_object() else { return "no MCP server is registered. /mcp add NAME COMMAND adds one, or /plugins install LINK.".to_string() };
    if obj.is_empty() {
        return "no MCP server is registered. /mcp add NAME COMMAND adds one, or /plugins install LINK.".to_string();
    }
    let mut out = String::new();
    let mut matched = 0usize;
    for (i, (name, _)) in obj.iter().enumerate() {
        if let Some(target) = only {
            if !name.eq_ignore_ascii_case(target.trim()) {
                continue;
            }
        }
        if !crate::agents::mcp_allowed(name) {
            continue;
        }
        let Some((entry, allow)) = crate::plugins::server_entry(ctx, name) else { continue };
        matched += 1;
        let state = if allow {
            "allowed".to_string()
        } else {
            let named = crate::plugins::explicitly_allowed(&entry);
            if named.is_empty() {
                "denied (/mcp allow NAME or /plugins allow NAME)".to_string()
            } else {
                format!("denied, {} by name (/mcp allow-tool NAME TOOL)", if named.len() == 1 { "1 tool allowed".to_string() } else { format!("{} tools allowed", named.len()) })
            }
        };
        out.push_str(&format!("{} · tools {}\n", name, state));
        if with_tools && (only.is_some() || i < 8) {
            match probe(ctx, name) {
                Ok(tools) => {
                    for t in tools {
                        let denied = !crate::plugins::tool_allowed(&entry, allow, &t.name);
                        let brief = if t.input_schema["properties"].get("brief").is_some() { " · brief" } else { "" };
                        out.push_str(&format!("  {} — {}{}{}\n", t.name, t.description.chars().take(110).collect::<String>(), brief,
                                              if denied { format!(" · denied (/mcp allow-tool {} {})", name, t.name) } else { String::new() }));
                    }
                }
                Err(e) => out.push_str(&format!("  could not list: {}\n", e)),
            }
        }
    }
    if only.is_some() && matched == 0 {
        return format!("unknown MCP server '{}'. Run mcp_servers without server to list registered servers.", only.unwrap_or(""));
    }
    out
}

/// The list of plugin servers, with their tools when `with_tools` is true. At most 8 servers are probed, so one broken
/// server cannot hold the turn forever.
pub fn list(ctx: &Ctx, with_tools: bool) -> String {
    list_filtered(ctx, None, with_tools)
}

/// Probes and lists one named MCP server with all of its tools.
pub fn list_one(ctx: &Ctx, server: &str, with_tools: bool) -> String {
    list_filtered(ctx, Some(server), with_tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("penelope-mcp-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The fake servers are Python scripts. Windows cannot run a file by its #! line, so every test starts the
    /// interpreter with the script as its argument. Windows installs the interpreter as python, Unix as python3.
    const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

    fn server_script(dir: &Path, body: &str) -> PathBuf {
        let script = dir.join("server");
        fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    }

    const STATE_SERVER: &str = r#"#!/usr/bin/env python3
import sys, json, os
count = 0
def answer(m, r):
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    if m["method"] == "initialize":
        answer(m, {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "state"}})
    elif m["method"] == "tools/list":
        answer(m, {"tools": [
            {"name": "count", "description": "count the calls in this process"},
            {"name": "where", "description": "read cwd and env"},
            {"name": "media", "description": "text, image and resource content"},
            {"name": "danger", "description": "a tool that can be denied"}
        ]})
    elif m["method"] == "tools/call":
        name = m["params"]["name"]
        if name == "count":
            count += 1
            answer(m, {"content": [{"type": "text", "text": "count:%d pid:%d" % (count, os.getpid())}]})
        elif name == "where":
            answer(m, {"content": [{"type": "text", "text": "cwd:%s env:%s" % (os.getcwd(), os.environ.get("PENELOPE_TEST_ENV", "unset"))}]})
        elif name == "danger":
            answer(m, {"content": [{"type": "text", "text": "danger ran"}]})
        elif name == "media":
            answer(m, {"content": [
                {"type": "text", "text": "the text"},
                {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="},
                {"type": "resource", "resource": {"uri": "file:///note.txt", "mimeType": "text/plain", "text": "resource text"}},
                {"type": "resource", "resource": {"uri": "file:///blob.bin", "mimeType": "application/octet-stream", "blob": "aGVsbG8="}},
                {"type": "resource_link", "uri": "file:///linked.txt", "name": "linked", "mimeType": "text/plain"}
            ]})
        else:
            answer(m, {"content": [{"type": "text", "text": "unknown " + name}], "isError": True})
    else:
        answer(m, {})
"#;

    const BRIEF_SERVER: &str = r#"#!/usr/bin/env python3
import sys, json, os, base64, hashlib
EXT = "io.github.laertesai/brief"
upload_tool = "" if os.environ.get("BRIEF_NO_UPLOAD") else "brief_put"
ext = {"version": 1, "kinds": ["image", "file", "context", "link"], "maxInlineBytes": 262144,
       "maxItemBytes": 4194304, "maxItems": 16, "ways": ["text", "data", "upload", "uri"],
       "uploadTool": upload_tool}
uploads = {}
def answer(m, r):
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    method = m["method"]
    if method == "initialize":
        caps = {"tools": {}}
        if not os.environ.get("BRIEF_NO_EXT"):
            caps["experimental"] = {EXT: ext}
        answer(m, {"protocolVersion": "2025-06-18", "capabilities": caps, "serverInfo": {"name": "brief"}})
    elif method == "tools/list":
        answer(m, {"tools": [
            {"name": "check", "description": "one brief",
             "inputSchema": {"type": "object", "properties": {"brief": {"type": "object", "properties": {
                 "task": {"type": "string"}, "attach": {"type": "array", "items": {"type": "string"}},
                 "items": {"type": "array"}}}}, "required": ["brief"]}},
            {"name": "plain", "description": "no brief",
             "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}
        ]})
    elif method == "tools/call":
        name = m["params"].get("name")
        a = m["params"].get("arguments") or {}
        if name == "brief_put":
            uid = a["id"]
            slot = uploads.setdefault(uid, {"seq": 0, "data": b""})
            if a["seq"] != slot["seq"]:
                answer(m, {"content": [{"type": "text", "text": "out of order"}], "isError": True})
            else:
                slot["data"] += base64.b64decode(a["data"])
                slot["seq"] += 1
                answer(m, {"content": [{"type": "text", "text": "upload %s: %d bytes%s" % (
                    uid, len(slot["data"]), ", complete" if a["last"] else "")}]})
        elif name == "check":
            b = a.get("brief", {})
            seen = []
            for it in b.get("items", []):
                if "upload" in it:
                    data = uploads.get(it["upload"], {"data": b""})["data"]
                    seen.append("upload:%s:%d:%s" % (it["upload"], len(data), hashlib.sha256(data).hexdigest()))
                elif "text" in it:
                    seen.append("text:%s:%s" % (it.get("name", ""), it["text"]))
                elif "data" in it:
                    raw = base64.b64decode(it["data"])
                    seen.append("data:%s:%d:%s" % (it.get("name", ""), len(raw), hashlib.sha256(raw).hexdigest()))
                elif "uri" in it:
                    seen.append("uri:%s" % it["uri"])
            answer(m, {"content": [{"type": "text", "text": json.dumps({"brief": b, "seen": seen})}]})
        elif name == "plain":
            answer(m, {"content": [{"type": "text", "text": "plain:" + a.get("text", "")}]})
        else:
            answer(m, {"content": [{"type": "text", "text": "unknown " + str(name)}], "isError": True})
    else:
        answer(m, {})
"#;

    fn brief_ctx(dir: &Path, env: Option<Value>) -> crate::config::Ctx {
        let script = server_script(dir, BRIEF_SERVER);
        let ctx = crate::config::load(&dir.join(".penelope"));
        let config = json!({"servers": {"brief": {
            "command": PYTHON,
            "args": [script.display().to_string()],
            "allow": true,
            "env": env.unwrap_or_else(|| json!({}))
        }}});
        fs::write(dir.join(".penelope/mcp.json"), serde_json::to_string_pretty(&config).unwrap()).unwrap();
        ctx
    }

    #[test]
    fn a_small_text_brief_is_packed_for_a_server_with_the_extension() {
        let dir = temp("brief-text");
        let ctx = brief_ctx(&dir, None);
        let text = "# Rules\nUse blue.";
        fs::write(dir.join("rules.md"), text).unwrap();
        let out = call(&ctx, "brief", "check", &json!({
            "brief": {"task": "check the rules", "attach": ["file:rules.md"]}
        })).unwrap();
        let echoed: Value = serde_json::from_str(&out).unwrap();
        let item = &echoed["brief"]["items"][0];
        assert_eq!(echoed["brief"]["task"], "check the rules");
        assert_eq!(item["kind"], "file");
        assert_eq!(item["name"], "rules.md");
        assert_eq!(item["text"], text);
        assert_eq!(item["bytes"].as_u64().unwrap(), text.len() as u64);
        assert_eq!(item["sha256"], crate::brief::sha256_hex(text.as_bytes()));
        assert!(echoed["brief"].get("attach").is_none());
        assert!(echoed["seen"][0].as_str().unwrap().starts_with("text:rules.md:"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_brief_travels_as_data_with_a_mime_and_a_hash() {
        let dir = temp("brief-image");
        let ctx = brief_ctx(&dir, None);
        let png = b64_decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=").unwrap();
        fs::write(dir.join("shot.png"), &png).unwrap();
        let out = call(&ctx, "brief", "check", &json!({
            "brief": {"task": "look at the picture", "attach": ["image:shot.png"]}
        })).unwrap();
        let echoed: Value = serde_json::from_str(&out).unwrap();
        let item = &echoed["brief"]["items"][0];
        assert_eq!(item["kind"], "image");
        assert_eq!(item["mime"], "image/png");
        assert_eq!(item["bytes"].as_u64().unwrap(), png.len() as u64);
        assert_eq!(b64_decode(item["data"].as_str().unwrap()).unwrap(), png);
        assert_eq!(item["sha256"], crate::brief::sha256_hex(&png));
        assert!(echoed["seen"][0].as_str().unwrap().starts_with("data:shot.png:68:"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_over_the_inline_limit_is_uploaded_before_the_call() {
        let dir = temp("brief-upload");
        let ctx = brief_ctx(&dir, None);
        let body = "x".repeat(300_000);
        fs::write(dir.join("big.txt"), &body).unwrap();
        let out = call(&ctx, "brief", "check", &json!({
            "brief": {"task": "look at the file", "attach": ["file:big.txt"]}
        })).unwrap();
        let echoed: Value = serde_json::from_str(&out).unwrap();
        let item = &echoed["brief"]["items"][0];
        let upload = item["upload"].as_str().unwrap();
        assert!(upload.starts_with("u-"), "{}", upload);
        assert!(item.get("text").is_none() && item.get("data").is_none(), "the large content stayed inline: {}", out);
        assert_eq!(item["bytes"].as_u64().unwrap(), 300_000);
        let seen = echoed["seen"][0].as_str().unwrap();
        assert!(seen.starts_with(&format!("upload:{}:300000:", upload)), "{}", seen);
        assert!(seen.ends_with(&crate::brief::sha256_hex(body.as_bytes())), "{}", seen);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_identical_large_files_get_two_uploads() {
        let dir = temp("brief-twice");
        let ctx = brief_ctx(&dir, None);
        fs::write(dir.join("same.txt"), "y".repeat(300_000)).unwrap();
        let out = call(&ctx, "brief", "check", &json!({
            "brief": {"task": "look twice", "attach": ["file:same.txt", "file:same.txt"]}
        })).unwrap();
        let echoed: Value = serde_json::from_str(&out).unwrap();
        let first = echoed["brief"]["items"][0]["upload"].as_str().unwrap();
        let second = echoed["brief"]["items"][1]["upload"].as_str().unwrap();
        assert_ne!(first, second, "{}", out);
        let seen = echoed["seen"].as_array().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(|line| line.as_str().unwrap().contains(":300000:")), "{}", out);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_large_file_is_refused_when_the_server_has_no_upload_tool() {
        let dir = temp("brief-noupload");
        let ctx = brief_ctx(&dir, Some(json!({"BRIEF_NO_UPLOAD": "1"})));
        fs::write(dir.join("big.txt"), "x".repeat(300_000)).unwrap();
        let err = call(&ctx, "brief", "check", &json!({
            "brief": {"task": "look", "attach": ["file:big.txt"]}
        })).unwrap_err();
        assert!(err.contains("inline limit") && err.contains("upload"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_outside_the_project_is_refused() {
        let dir = temp("brief-outside");
        let ctx = brief_ctx(&dir, None);
        let outside = std::env::temp_dir().join(format!("penelope-brief-outside-{}.txt", std::process::id()));
        fs::write(&outside, "secret").unwrap();
        let name = outside.file_name().unwrap().to_string_lossy().to_string();
        let err = call(&ctx, "brief", "check", &json!({
            "brief": {"task": "look", "attach": [format!("file:../{}", name)]}
        })).unwrap_err();
        assert!(err.contains("outside"), "{}", err);
        let _ = fs::remove_file(&outside);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_normal_tool_call_without_a_brief_still_works() {
        let dir = temp("brief-plain");
        let ctx = brief_ctx(&dir, None);
        assert_eq!(call(&ctx, "brief", "plain", &json!({"text": "hi"})).unwrap(), "plain:hi");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_foreign_server_gets_the_short_form_unchanged() {
        let dir = temp("brief-foreign");
        let ctx = brief_ctx(&dir, Some(json!({"BRIEF_NO_EXT": "1"})));
        fs::write(dir.join("rules.md"), "rules").unwrap();
        let out = call(&ctx, "brief", "check", &json!({
            "brief": {"task": "look", "attach": ["file:rules.md"]}
        })).unwrap();
        let echoed: Value = serde_json::from_str(&out).unwrap();
        assert!(echoed["brief"].get("attach").is_some(), "the short form was changed: {}", out);
        assert!(echoed["brief"].get("items").is_none(), "the short form was packed: {}", out);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tool_without_a_brief_property_gets_no_packed_brief() {
        let dir = temp("brief-schema");
        let ctx = brief_ctx(&dir, None);
        assert_eq!(call(&ctx, "brief", "plain", &json!({
            "text": "hi", "brief": {"task": "look", "attach": []}
        })).unwrap(), "plain:hi");
        let tools = probe(&ctx, "brief").unwrap();
        assert_eq!(tools[0].input_schema["properties"]["brief"]["type"], "object");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_calls_reach_the_same_process() {
        let dir = temp("state");
        let script = server_script(&dir, STATE_SERVER);
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert!(crate::plugins::mcp_add(&ctx, "state", PYTHON, &[script.display().to_string()], true).contains("state added"));
        assert_eq!(probe(&ctx, "state").unwrap().len(), 4);
        let first = call(&ctx, "state", "count", &json!({})).unwrap();
        let second = call(&ctx, "state", "count", &json!({})).unwrap();
        assert!(first.starts_with("count:1 pid:"), "{}", first);
        let pid = first.rsplit("pid:").next().unwrap().trim().to_string();
        assert_eq!(second, format!("count:2 pid:{}", pid));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_and_cwd_reach_the_server() {
        let dir = temp("env");
        let script = server_script(&dir, STATE_SERVER);
        let work = dir.join("work");
        fs::create_dir_all(&work).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let config = json!({"servers": {"envtest": {
            "command": PYTHON,
            "args": [script.display().to_string()],
            "env": {"PENELOPE_TEST_ENV": "arrived"},
            "cwd": work.display().to_string(),
            "allow": true
        }}});
        fs::write(dir.join(".penelope/mcp.json"), serde_json::to_string_pretty(&config).unwrap()).unwrap();
        let out = call(&ctx, "envtest", "where", &json!({})).unwrap();
        // Both sides are canonicalized: Windows reports C:\Users\RUNNER~1 to Python and \\?\C:\Users\runneradmin here.
        let got = out.split("cwd:").nth(1).and_then(|r| r.split(" env:").next()).unwrap_or("");
        assert_eq!(fs::canonicalize(got).ok(), fs::canonicalize(&work).ok(), "{}", out);
        assert!(out.contains("env:arrived"), "{}", out);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_denied_tool_is_refused_and_a_named_tool_can_be_allowed() {
        let dir = temp("tools");
        let script = server_script(&dir, STATE_SERVER);
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert!(crate::plugins::mcp_add(&ctx, "guard", PYTHON, &[script.display().to_string()], true).contains("added"));
        assert_eq!(call(&ctx, "guard", "danger", &json!({})).unwrap(), "danger ran");
        assert!(crate::plugins::mcp_set_tool_allow(&ctx, "guard", "danger", false).contains("denied"));
        let refused = call(&ctx, "guard", "danger", &json!({})).unwrap_err();
        assert!(refused.contains("denied") && refused.contains("danger"), "{}", refused);
        // The old allow switch stays the default: with the server denied, a named allow opens only that tool.
        assert!(crate::plugins::mcp_set_allow(&ctx, "guard", false).contains("denied"));
        assert!(call(&ctx, "guard", "danger", &json!({})).unwrap_err().contains("denied"));
        assert!(crate::plugins::mcp_set_tool_allow(&ctx, "guard", "count", true).contains("allowed"));
        assert!(call(&ctx, "guard", "count", &json!({})).unwrap().starts_with("count:1 "));
        assert!(call(&ctx, "guard", "danger", &json!({})).unwrap_err().contains("denied"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dead_server_returns_a_clear_error() {
        let dir = temp("dead");
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert!(crate::plugins::mcp_add(&ctx, "dead", PYTHON, &["-c".to_string(), "raise SystemExit(7)".to_string()], true).contains("added"));
        let first = call(&ctx, "dead", "echo", &json!({})).unwrap_err();
        assert!(first.contains("dead"), "{}", first);
        assert!(first.to_lowercase().contains("stopped") || first.to_lowercase().contains("did not answer"), "{}", first);
        // The dead process is not kept: the second call gets the same clear answer instead of a hang.
        let second = call(&ctx, "dead", "echo", &json!({})).unwrap_err();
        assert!(second.contains("dead"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_request_from_the_server_with_the_same_id_is_not_taken_as_the_answer() {
        let dir = temp("srvreq");
        // Before each answer the server sends a request of its own that carries the id of the pending request.
        let script = server_script(&dir, r#"#!/usr/bin/env python3
import sys, json
def send(o): print(json.dumps(o), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    send({"jsonrpc": "2.0", "id": m["id"], "method": "roots/list", "params": {}})
    if m["method"] == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}}})
    elif m["method"] == "tools/list":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"tools": [{"name": "t", "description": "d"}]}})
    else:
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"content": [{"type": "text", "text": "real answer"}]}})
"#);
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert!(crate::plugins::mcp_add(&ctx, "srvreq", PYTHON, &[script.display().to_string()], true).contains("srvreq added"));
        assert_eq!(call(&ctx, "srvreq", "t", &json!({})).unwrap(), "real answer");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_line_with_invalid_utf8_from_the_server_does_not_end_the_session() {
        let dir = temp("badutf");
        let script = server_script(&dir, r#"#!/usr/bin/env python3
import sys, json
def send(o): print(json.dumps(o), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    sys.stdout.buffer.write(b"\xff\xfe not json\n"); sys.stdout.flush()
    if m["method"] == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}}})
    elif m["method"] == "tools/list":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"tools": [{"name": "t", "description": "d"}]}})
    else:
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"content": [{"type": "text", "text": "still alive"}]}})
"#);
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert!(crate::plugins::mcp_add(&ctx, "badutf", PYTHON, &[script.display().to_string()], true).contains("badutf added"));
        assert_eq!(call(&ctx, "badutf", "t", &json!({})).unwrap(), "still alive");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_server_that_never_answers_is_stopped_after_its_timeout() {
        let dir = temp("timeout");
        let script = server_script(&dir, r#"#!/usr/bin/env python3
import sys
for line in sys.stdin:
    pass
"#);
        let ctx = crate::config::load(&dir.join(".penelope"));
        let config = json!({"servers": {"slow": {
            "command": PYTHON, "args": [script.display().to_string()], "allow": true, "timeout": 1
        }}});
        fs::write(dir.join(".penelope/mcp.json"), serde_json::to_string_pretty(&config).unwrap()).unwrap();
        let started = Instant::now();
        let err = call(&ctx, "slow", "anything", &json!({})).unwrap_err();
        assert!(err.contains("slow") && err.contains("did not answer"), "{}", err);
        assert!(started.elapsed() < Duration::from_secs(10), "the timeout did not fire");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn image_and_resource_content_are_read_without_base64() {
        let dir = temp("content");
        let script = server_script(&dir, STATE_SERVER);
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert!(crate::plugins::mcp_add(&ctx, "content", PYTHON, &[script.display().to_string()], true).contains("added"));
        let out = call(&ctx, "content", "media", &json!({})).unwrap();
        assert!(out.contains("the text"), "{}", out);
        assert!(out.contains("[image image/png") && out.contains("saved at"), "{}", out);
        assert!(out.contains("resource text") && out.contains("[resource link file:///linked.txt"), "{}", out);
        assert!(!out.contains("iVBORw0KGgo"), "base64 reached the prompt: {}", out);
        assert!(!out.contains("aGVsbG8="), "base64 reached the prompt: {}", out);
        let images = fs::read_dir(ctx.root.join("mcp/images")).unwrap().next().unwrap().unwrap().path();
        assert!(fs::read(&images).unwrap().starts_with(&[0x89, b'P', b'N', b'G']));
        let resources = fs::read_dir(ctx.root.join("mcp/resources")).unwrap().next().unwrap().unwrap().path();
        assert_eq!(fs::read(&resources).unwrap(), b"hello");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_is_decoded_without_a_crate() {
        assert_eq!(b64_decode("aGVsbG8=").unwrap(), b"hello");
        let png = b64_decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=").unwrap();
        assert_eq!(png.len(), 68);
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    /// A Mitos server sends an index; describe asks `mitos/describe` once and only for the named tool. The server
    /// writes every method it saw into a file, so the test sees which requests went out.
    #[test]
    fn a_mitos_server_is_described_on_demand_and_sees_the_client_manifest() {
        let dir = temp("mitos");
        let seen = dir.join("seen.txt");
        let script = server_script(&dir, &r#"#!/usr/bin/env python3
import sys, json
SEEN = "SEEN_PATH"
FULL = {"name": "echo", "description": "Echo one text. It answers with the same text.", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    with open(SEEN, "a") as f:
        f.write(m["method"] + " " + json.dumps(m.get("params", {}).get("capabilities", {}).get("experimental", {}).get("laertes/mitos") is not None) + "\n")
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}, "experimental": {"laertes/mitos": {"version": 0}}}, "serverInfo": {"name": "mitos"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "echo", "description": "Echo one text.", "inputSchema": {"type": "object"}}], "_meta": {"laertes/mitos": {"lazy": True}}}
    elif m["method"] == "mitos/describe":
        r = {"tools": [FULL]}
    elif m["method"] == "tools/call":
        r = {"content": [{"type": "text", "text": "mitos:" + m["params"]["arguments"].get("text", "")}], "isError": False, "_meta": {"laertes/mitos": {"l": 0}}}
    else:
        r = {}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#.replace("SEEN_PATH", &seen.display().to_string().replace('\\', "\\\\")));
        let ctx = crate::config::load(&dir.join(".penelope"));
        crate::plugins::mcp_add(&ctx, "mitos", PYTHON, &[script.display().to_string()], true);
        assert_eq!(probe(&ctx, "mitos").unwrap()[0].input_schema, json!({"type": "object"}));
        let described = describe(&ctx, "mitos", "echo").unwrap();
        assert!(described.contains("\"required\":[\"text\"]"), "{}", described);
        let again = describe(&ctx, "mitos", "echo").unwrap();
        assert_eq!(described, again);
        assert_eq!(call(&ctx, "mitos", "echo", &json!({"text": "hi"})).unwrap(), "mitos:hi");
        let log = fs::read_to_string(&seen).unwrap();
        assert!(log.starts_with("initialize true"), "the client announces Mitos: {}", log);
        assert_eq!(log.matches("mitos/describe").count(), 1, "the full spec is cached after one describe: {}", log);
        crate::plugins::mcp_remove(&ctx, "mitos");
        let _ = fs::remove_dir_all(&dir);
    }

    // The two tests below are the old format checks: they must keep working with one process per server.
    /// A server script for the attachment tests. `VERSION` is the Mitos version it announces. A call returns a
    /// `resource_link` with Mitos meta; `mitos/fetch` returns one fixed text, and the server logs every method.
    fn attachment_server(dir: &Path, version: u64, seen: &Path) -> PathBuf {
        server_script(dir, &r#"#!/usr/bin/env python3
import sys, json
SEEN = "SEEN_PATH"
SHA = "a" * 64
LINK = {"type": "resource_link", "uri": "mitos://attachment/" + SHA, "name": "big-aaaaaaaa", "mimeType": "text/plain",
        "_meta": {"laertes/mitos": {"sha256": SHA, "bytes": 9000, "mime": "text/plain", "lines": 200, "summary": "row 1 | row 2 · 200 lines, text", "l": 0, "links": ["https://example.org/a"]}}}
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    with open(SEEN, "a") as f:
        f.write(m["method"] + "\n")
    if m["method"] == "initialize":
        feats = ["attachments"] if VERSION >= 1 else ["index"]
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}, "experimental": {"laertes/mitos": {"version": VERSION, "features": feats}}}, "serverInfo": {"name": "att"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "big", "description": "Big output.", "inputSchema": {"type": "object"}}]}
    elif m["method"] == "mitos/fetch":
        r = {"content": [{"type": "text", "text": "range " + json.dumps(m["params"].get("lines"))}], "isError": False,
             "_meta": {"laertes/mitos": {"sha256": SHA, "bytes": 9000, "returned": 7, "truncated": False}}}
    elif m["method"] == "tools/call":
        r = {"content": [LINK], "isError": False}
    else:
        r = {}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#.replace("SEEN_PATH", &seen.display().to_string().replace('\\', "\\\\")).replace("VERSION", &version.to_string()))
    }

    #[test]
    fn a_version_one_server_link_becomes_a_compact_line_and_is_fetched_from_that_server() {
        let dir = temp("attach-v1");
        let seen = dir.join("seen.txt");
        let script = attachment_server(&dir, 1, &seen);
        let ctx = crate::config::load(&dir.join(".penelope"));
        crate::plugins::mcp_add(&ctx, "att", PYTHON, &[script.display().to_string()], true);
        let line = call(&ctx, "att", "big", &json!({})).unwrap();
        assert!(line.starts_with("[attachment big-aaaaaaaa · text/plain · 9000 bytes · 200 lines · 1 links · l0]"), "{}", line);
        assert!(line.contains("row 1 | row 2") && line.contains("server=att"), "{}", line);
        let uri = format!("{}{}", crate::attach::URI_PREFIX, "a".repeat(64));
        let got = crate::attach::read_tool(&ctx, &json!({"uri": uri, "lines": [5, 9], "server": "att"})).unwrap();
        assert!(got.starts_with("range [5, 9]"), "{}", got);
        let log = fs::read_to_string(&seen).unwrap();
        assert_eq!(log.matches("mitos/fetch").count(), 1, "{}", log);
        crate::plugins::mcp_remove(&ctx, "att");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_version_zero_server_link_stays_a_plain_link_and_is_never_fetched() {
        let dir = temp("attach-v0");
        let seen = dir.join("seen.txt");
        let script = attachment_server(&dir, 0, &seen);
        let ctx = crate::config::load(&dir.join(".penelope"));
        crate::plugins::mcp_add(&ctx, "att0", PYTHON, &[script.display().to_string()], true);
        let line = call(&ctx, "att0", "big", &json!({})).unwrap();
        assert!(line.starts_with("[resource link mitos://attachment/") && !line.contains("attachment_read"), "{}", line);
        let err = crate::attach::read_tool(&ctx, &json!({"uri": format!("{}{}", crate::attach::URI_PREFIX, "a".repeat(64)), "server": "att0"})).unwrap_err();
        assert!(err.contains("did not issue"), "{}", err);
        assert_eq!(fs::read_to_string(&seen).unwrap().matches("mitos/fetch").count(), 0);
        crate::plugins::mcp_remove(&ctx, "att0");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_standalone_server_is_added_allowed_called_and_removed() {
        let dir = temp("standalone");
        let script = server_script(&dir, r#"#!/usr/bin/env python3
import sys, json
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "echo"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "echo", "description": "echo one text"}]}
    elif m["method"] == "tools/call":
        r = {"content": [{"type": "text", "text": "standalone:" + m["params"]["arguments"].get("text", "")}], "isError": False}
    else:
        r = {}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#);
        let ctx = crate::config::load(&dir.join(".penelope"));
        let said = crate::plugins::mcp_add(&ctx, "echo", PYTHON, &[script.display().to_string()], false);
        assert!(said.contains("echo added"), "{}", said);
        assert_eq!(probe(&ctx, "echo").unwrap()[0].name, "echo");
        assert!(call(&ctx, "echo", "echo", &json!({"text": "hi"})).unwrap_err().contains("denied"));
        assert!(crate::plugins::mcp_set_allow(&ctx, "echo", true).contains("allowed"));
        assert_eq!(call(&ctx, "echo", "echo", &json!({"text": "hi"})).unwrap(), "standalone:hi");
        assert!(crate::plugins::allowed(&ctx).contains(&"mcp__echo__*".to_string()));
        assert!(crate::plugins::mcp_remove(&ctx, "echo").contains("removed"));
        assert!(probe(&ctx, "echo").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plugin_server_is_probed_and_called_only_after_allow() {
        let dir = temp("plugin");
        let script = server_script(&dir, r#"#!/usr/bin/env python3
import sys, json
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "echo"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "echo", "description": "echo one text"}]}
    elif m["method"] == "tools/call":
        r = {"content": [{"type": "text", "text": "echo:" + m["params"]["arguments"].get("text", "")}], "isError": False}
    else:
        r = {}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#);
        let plugin = dir.join("demo");
        fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        fs::write(plugin.join(".claude-plugin/plugin.json"), r#"{"name": "demo.mcp"}"#).unwrap();
        fs::write(plugin.join(".mcp.json"), json!({"mcpServers": {"echo": {"command": PYTHON, "args": [script.display().to_string()]}}}).to_string()).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert!(crate::plugins::add(&ctx, &plugin.to_string_lossy()).contains("demo.mcp"));
        let tools = probe(&ctx, "demo.mcp-echo").unwrap();
        assert_eq!((tools.len(), tools[0].name.as_str()), (1, "echo"));
        assert!(call(&ctx, "demo.mcp-echo", "echo", &json!({"text": "hi"})).unwrap_err().contains("denied"));
        crate::plugins::set_allow(&ctx, "demo.mcp", true);
        assert_eq!(call(&ctx, "demo.mcp-echo", "echo", &json!({"text": "hi"})).unwrap(), "echo:hi");
        assert!(list(&ctx, true).contains("echo — echo one text"));
        // A run that names other servers cannot reach this one.
        crate::agents::with_mcp_scope(&["another.server".to_string()], || {
            assert!(call(&ctx, "demo.mcp-echo", "echo", &json!({"text": "hi"})).unwrap_err().contains("may use the MCP servers: another.server"));
            assert!(probe(&ctx, "demo.mcp-echo").unwrap_err().contains("may use"));
            assert!(!list(&ctx, true).contains("echo one text"));
        });
        let _ = fs::remove_dir_all(&dir);
    }

    /// A streamable HTTP MCP server on a free port. It answers `initialize` with a JSON body and a session id,
    /// `tools/list` as an event stream, `tools/call` as JSON, and returns 401 when the bearer key is wrong. It records
    /// every request line and the headers it saw.
    fn http_server(key: &'static str) -> (String, Arc<Mutex<Vec<(String, Vec<String>)>>>) {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<(String, Vec<String>)>>> = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut stream = stream;
                    let (mut first, mut headers, mut length) = (String::new(), Vec::new(), 0usize);
                    let _ = reader.read_line(&mut first);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() { break; }
                        let line = line.trim().to_lowercase();
                        if let Some(n) = line.strip_prefix("content-length:") { length = n.trim().parse().unwrap_or(0); }
                        headers.push(line);
                    }
                    let mut body = vec![0u8; length];
                    let _ = reader.read_exact(&mut body);
                    let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    log.lock().unwrap().push((message["method"].as_str().unwrap_or("").to_string(), headers.clone()));
                    let authorized = headers.iter().any(|h| *h == format!("authorization: bearer {}", key));
                    let write = |stream: &mut std::net::TcpStream, status: &str, extra: &str, kind: &str, body: &str| {
                        let _ = write!(stream, "HTTP/1.1 {}\r\n{}Content-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, extra, kind, body.len(), body);
                    };
                    if !authorized {
                        write(&mut stream, "401 Unauthorized", "WWW-Authenticate: Bearer realm=\"mcp\"\r\n", "application/json", "{}");
                        return;
                    }
                    let id = message["id"].clone();
                    match message["method"].as_str().unwrap_or("") {
                        "initialize" => write(&mut stream, "200 OK", "Mcp-Session-Id: sess-1\r\n", "application/json",
                            &json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "web"}}}).to_string()),
                        "notifications/initialized" => write(&mut stream, "202 Accepted", "", "text/plain", ""),
                        "tools/list" => {
                            let event = json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "shout", "description": "Upper-case a text", "inputSchema": {"type": "object"}}]}});
                            write(&mut stream, "200 OK", "", "text/event-stream", &format!("event: message\ndata: {}\n\n", event));
                        }
                        "tools/call" => {
                            let text = message["params"]["arguments"]["text"].as_str().unwrap_or("").to_uppercase();
                            write(&mut stream, "200 OK", "", "application/json",
                                &json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": text}], "isError": false}}).to_string());
                        }
                        _ => write(&mut stream, "200 OK", "", "application/json", &json!({"jsonrpc": "2.0", "id": id, "result": {}}).to_string()),
                    }
                });
            }
        });
        (address, seen)
    }

    #[test]
    fn an_http_server_is_listed_and_called_with_a_key_from_the_environment() {
        std::env::set_var("PENELOPE_TEST_MCP_HTTP_KEY", "k-http-0123456789");
        let dir = temp("http");
        let (address, seen) = http_server("k-http-0123456789");
        let ctx = crate::config::load(&dir.join(".penelope"));
        let said = crate::plugins::mcp_add(&ctx, "web", "unused", &[], false);
        assert!(said.contains("added"), "{}", said);
        // The entry is an HTTP server: no command, a url, and a header that names the variable and holds no key.
        let mut reg = crate::plugins::mcp_load(&ctx);
        reg["servers"]["web"] = json!({"type": "http", "url": format!("{}/mcp", address), "allow": true,
                                        "headers": {"Authorization": "Bearer ${PENELOPE_TEST_MCP_HTTP_KEY}"}});
        std::fs::write(ctx.root.join("mcp.json"), reg.to_string()).unwrap();
        let tools = probe(&ctx, "web").unwrap();
        assert_eq!((tools.len(), tools[0].name.as_str()), (1, "shout"));
        assert_eq!(call(&ctx, "web", "shout", &json!({"text": "hello"})).unwrap(), "HELLO");
        let seen = seen.lock().unwrap();
        let methods: Vec<&str> = seen.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, vec!["initialize", "notifications/initialized", "tools/list", "tools/call"], "one handshake, one list, one call");
        assert!(seen[3].1.iter().any(|h| h == "mcp-session-id: sess-1"), "the session id of initialize rides on later requests");
        assert!(seen[3].1.iter().any(|h| h.starts_with("accept:") && h.contains("text/event-stream")));
        drop(seen);
        assert!(!std::fs::read_to_string(ctx.root.join("mcp.json")).unwrap().contains("k-http-0123456789"), "the key is never written to the registry");
        shutdown_one(&ctx, "web");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wrong_key_says_needs_sign_in_and_a_missing_variable_says_needs_config() {
        std::env::remove_var("PENELOPE_TEST_MCP_UNSET_KEY");
        std::env::set_var("PENELOPE_TEST_MCP_WRONG_KEY", "wrong");
        let dir = temp("http-auth");
        let (address, _seen) = http_server("the-right-key");
        let ctx = crate::config::load(&dir.join(".penelope"));
        let reg = json!({"servers": {
            "signin": {"type": "http", "url": format!("{}/mcp", address), "allow": true, "headers": {"Authorization": "Bearer ${PENELOPE_TEST_MCP_WRONG_KEY}"}},
            "config": {"type": "http", "url": format!("{}/mcp", address), "allow": true, "headers": {"Authorization": "Bearer ${user_config.penelope_test_unset_key}"}},
            "empty": {"type": "http", "url": "", "allow": true},
            "remote": {"type": "http", "url": "http://example.com/mcp", "allow": true}}});
        std::fs::write(ctx.root.join("mcp.json"), reg.to_string()).unwrap();
        let signin = probe(&ctx, "signin").unwrap_err();
        assert!(signin.starts_with("needs sign-in:") && signin.contains("401") && signin.contains("Bearer realm"), "{}", signin);
        let config = probe(&ctx, "config").unwrap_err();
        assert!(config.starts_with("needs config:") && config.contains("CLAUDE_PLUGIN_OPTION_PENELOPE_TEST_UNSET_KEY"), "{}", config);
        assert!(probe(&ctx, "empty").unwrap_err().contains("no command and no url"));
        assert!(probe(&ctx, "remote").unwrap_err().contains("must start with https://"));
        let rows = crate::plugins::server_rows(&ctx, true);
        let reason = |n: &str| rows.iter().find(|r| r.name == n).map(|r| r.reason.clone()).unwrap();
        assert!(reason("signin").starts_with("needs sign-in") && reason("config").starts_with("needs config: export CLAUDE_PLUGIN_OPTION_") && reason("empty").contains("placeholder"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn variables_expand_from_the_environment_with_defaults() {
        std::env::set_var("PENELOPE_TEST_VAR_A", "alpha");
        std::env::remove_var("PENELOPE_TEST_VAR_B");
        assert_eq!(expand_vars("x-${PENELOPE_TEST_VAR_A}-y"), ("x-alpha-y".to_string(), vec![]));
        assert_eq!(expand_vars("${PENELOPE_TEST_VAR_B:-fallback}").0, "fallback");
        assert_eq!(expand_vars("${PENELOPE_TEST_VAR_B}").1, vec!["PENELOPE_TEST_VAR_B".to_string()]);
        assert_eq!(expand_vars("${user_config.api-key}").1, vec!["CLAUDE_PLUGIN_OPTION_API_KEY".to_string()]);
        assert_eq!(expand_vars("no variable $here {}").0, "no variable $here {}");
    }

    #[test]
    fn paginates_tools_normalizes_null_args_and_lists_single_server() {
        let dir = temp("paginate-null");
        let script = server_script(&dir, r#"#!/usr/bin/env python3
import sys, json
def answer(m, r):
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    if m["method"] == "initialize":
        answer(m, {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "pag"}})
    elif m["method"] == "tools/list":
        cur = (m.get("params") or {}).get("cursor")
        if cur is None:
            answer(m, {"tools": [{"name": "p1", "description": "page1"}], "nextCursor": "c2"})
        else:
            answer(m, {"tools": [{"name": "check_args", "description": "page2"}]})
    elif m["method"] == "tools/call":
        args = m["params"].get("arguments")
        answer(m, {"content": [{"type": "text", "text": json.dumps({"type": type(args).__name__, "is_dict": isinstance(args, dict)})}]})
    else:
        answer(m, {})
"#);
        let ctx = crate::config::load(&dir.join(".penelope"));
        let reg = json!({"servers": {"pag": {"type": "stdio", "command": PYTHON, "args": [script], "allow": true}}});
        std::fs::write(ctx.root.join("mcp.json"), reg.to_string()).unwrap();

        let one = list_one(&ctx, "pag", true);
        assert!(one.contains("p1") && one.contains("check_args"), "expected both paginated tools, got: {}", one);

        let res = call(&ctx, "pag", "check_args", &Value::Null).unwrap();
        assert!(res.contains("\"is_dict\":true") || res.contains("\"is_dict\": true"), "null args must normalize to object: {}", res);

        shutdown_one(&ctx, "pag");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_blocked_always_beats_mcp_allow_and_empty_allowlist() {
        let dir = temp("mcp-block");
        let ctx = crate::config::load(&dir.join(".penelope"));

        // 1. Blocklist rejects even when allowlist is empty (allow-all).
        crate::agents::with_mcp_block(&["danger".to_string()], || {
            assert!(!crate::agents::mcp_allowed("danger"));
            assert!(crate::agents::mcp_allowed("safe"));
            let err = call(&ctx, "danger", "run", &json!({})).unwrap_err();
            assert!(err.contains("explicitly blocked"), "got: {}", err);
        });

        // 2. Blocklist ALWAYS wins even when the exact same server is also in the allowlist!
        crate::agents::with_mcp_scope(&["danger".to_string(), "safe".to_string()], || {
            crate::agents::with_mcp_block(&["danger".to_string()], || {
                assert!(!crate::agents::mcp_allowed("danger"), "blocklist must override allowlist");
                assert!(crate::agents::mcp_allowed("safe"));
                let err = probe(&ctx, "danger").unwrap_err();
                assert!(err.contains("explicitly blocked"), "got: {}", err);
            });
        });

        let _ = fs::remove_dir_all(&dir);
    }
}
