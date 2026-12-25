//! Which MCP servers may start.
//!
//! A server starts only after two answers of the person: an approval on the Laertes website and a confirmation in the
//! harness. Both are bound to one SHA-256 over command, arguments, working folder, address and the names of environment
//! variables and headers. The record lies in the state folder, which no model tool writes (`protect.rs`). The only way
//! to write it is `confirm`, and its `Grant` comes only from `poll_grant`, which asks the website itself.
//!
//! Servers that were allowed before this record existed are taken over once per project folder, if their file is older
//! than the record. A file that arrived later (a cloned or unpacked project) is not taken over.
//! Penelope's own tool server is added by the harness and never goes through `mcpclient`, so it needs no record.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Seconds between the answer of the website and the confirmation in the harness.
pub const GRANT_SECS: u64 = 600;

/// One server as the person sees and confirms it. Values of variables and headers are not part of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub url: String,
    pub cwd: String,
    /// Names of the environment variables, and `header:NAME` for the headers of a remote server. Sorted.
    pub env_names: Vec<String>,
    /// `standalone`, `plugin NAME` or the source of an import.
    pub origin: String,
}

impl Request {
    pub fn hash(&self) -> String {
        sha256_hex(&json!({"args": self.args, "command": self.command, "cwd": self.cwd, "env": self.env_names, "url": self.url}))
    }

    /// What the website gets: arguments and address without the values that look like secrets.
    pub fn web_spec(&self, action: &str, toolscan_summary: String) -> McpApprovalSpec {
        McpApprovalSpec {
            action: action.to_string(),
            name: self.name.clone(),
            command: self.command.clone(),
            args: redact_args(&self.args),
            url: redact_url(&self.url),
            env_names: self.env_names.clone(),
            toolscan_summary,
        }
    }
}

fn sha256_hex(value: &Value) -> String {
    // serde_json keeps the keys of a map sorted, so the bytes are canonical
    ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(value).unwrap_or_default()).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn secret_name(name: &str) -> bool {
    let low = name.to_lowercase();
    ["token", "secret", "password", "passwd", "apikey", "api-key", "api_key", "authorization", "bearer", "credential", "cookie"]
        .iter().any(|w| low.contains(w)) || low.trim_start_matches('-') == "key"
}

fn secret_value(value: &str) -> bool {
    let low = value.to_lowercase();
    low.contains("bearer ") || ["sk-", "ghp_", "gho_", "github_pat_", "lae_", "pen_desk_", "xoxb-", "xoxp-", "akia", "aiza"].iter().any(|p| low.starts_with(p))
}

/// An address without user name, password and query values.
pub fn redact_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else { return url.to_string() };
    if parsed.username().is_empty() && parsed.password().is_none() && parsed.query().is_none() {
        return url.to_string();
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    if parsed.query().is_some() {
        let names: Vec<String> = parsed.query_pairs().map(|(k, _)| format!("{k}=***")).collect();
        parsed.set_query(Some(&names.join("&")));
    }
    parsed.to_string()
}

pub fn redact_args(args: &[String]) -> Vec<String> {
    let mut hide_next = false;
    args.iter().map(|a| {
        if std::mem::take(&mut hide_next) {
            return "***".to_string();
        }
        if let Some((k, v)) = a.split_once('=').filter(|(k, _)| !k.contains("://")) {
            if secret_name(k) || secret_value(v) {
                return format!("{k}=***");
            }
        }
        if a.starts_with('-') && !a.contains('=') && secret_name(a) {
            hide_next = true;
            return a.clone();
        }
        if secret_value(a) {
            return "***".to_string();
        }
        if a.contains("://") { redact_url(a) } else { a.clone() }
    }).collect()
}

/// The request for one registered server.
pub fn request(ctx: &Ctx, name: &str) -> Result<Request, String> {
    let (entry, _) = crate::plugins::server_entry(ctx, name).ok_or_else(|| format!("no MCP server named {name}"))?;
    Ok(request_of(ctx, name, &entry))
}

fn request_of(ctx: &Ctx, name: &str, entry: &Value) -> Request {
    let text = |k: &str| entry[k].as_str().unwrap_or("").to_string();
    let names = |k: &str, prefix: &str| entry[k].as_object().map(|o| o.keys().map(|n| format!("{prefix}{n}")).collect::<Vec<_>>()).unwrap_or_default();
    let mut env_names = names("env", "");
    env_names.extend(names("headers", "header:"));
    env_names.sort();
    let origin = if crate::plugins::mcp_load(ctx)["servers"].get(name).is_some() {
        entry["imported_from"].as_str().unwrap_or("standalone").to_string()
    } else {
        crate::plugins::plugin_of_server(ctx, name).map(|p| format!("plugin {p}")).unwrap_or_else(|| "plugin".to_string())
    };
    Request {
        name: name.to_string(),
        command: text("command"),
        args: entry["args"].as_array().map(|a| a.iter().map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).collect()).unwrap_or_default(),
        url: text("url"),
        cwd: text("cwd"),
        env_names,
        origin,
    }
}

#[cfg(test)]
thread_local! {
    /// Tests of other modules register servers and call them at once; only tests of the gate switch it on.
    static STRICT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Runs a test with the gate on and a record of its own.
#[cfg(test)]
pub(crate) fn strict<T>(record: &Path, f: impl FnOnce() -> T) -> T {
    let before = STRICT.with(|s| s.replace(Some(record.to_path_buf())));
    let out = f();
    STRICT.with(|s| *s.borrow_mut() = before);
    out
}

fn active() -> bool {
    #[cfg(test)]
    return STRICT.with(|s| s.borrow().is_some());
    #[cfg(not(test))]
    true
}

fn record_path() -> PathBuf {
    #[cfg(test)]
    if let Some(p) = STRICT.with(|s| s.borrow().clone()) {
        return p;
    }
    crate::autoroute::state_dir().join("mcp-approved.json")
}

fn millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(u64::MAX)
}

fn load() -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(record_path()).ok()?).ok()
}

fn save(record: &Value) -> Result<(), String> {
    let path = record_path();
    let tmp = path.with_extension("tmp");
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new("."))).map_err(fail)?;
    std::fs::write(&tmp, serde_json::to_vec_pretty(record).unwrap_or_default()).map_err(fail)?;
    std::fs::rename(&tmp, &path).map_err(fail)
}

fn root_key(ctx: &Ctx) -> String {
    crate::files::real_target(&ctx.root).to_string_lossy().to_string()
}

fn entry_of(root: &str, request: &Request, via: &str, approval_id: &str) -> Value {
    json!({"root": root, "name": request.name, "hash": request.hash(), "via": via, "approval_id": approval_id, "at": millis(SystemTime::now())})
}

/// Creates the record and takes over, once per project folder, the servers that were allowed before the record existed.
/// Every writer of `mcp.json` and `plugins.json` calls it before it writes, so a new server is never among them.
pub fn adopt(ctx: &Ctx) {
    if !active() {
        return;
    }
    let root = root_key(ctx);
    // A new install has nothing to take over: without the settings of the person the cut-off is 0.
    let since = || if crate::platform::penelope_home().join("config.json").is_file() { millis(SystemTime::now()) } else { 0 };
    let mut record = load().unwrap_or_else(|| json!({"since": since(), "roots": [], "approved": []}));
    if record["roots"].as_array().is_some_and(|r| r.iter().any(|v| v.as_str() == Some(&root))) {
        return;
    }
    let since = record["since"].as_u64().unwrap_or(0);
    let older = |file: &str| std::fs::metadata(ctx.root.join(file)).ok().is_some_and(|m| {
        // the birth time as well: an unpacked archive can carry an old modification time
        let newest = m.modified().ok().into_iter().chain(m.created().ok()).map(millis).max();
        newest.is_some_and(|t| t <= since)
    });
    let standalone = crate::plugins::mcp_load(ctx);
    let names: Vec<String> = crate::plugins::servers(ctx).as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let mut taken = Vec::new();
    for name in names {
        let Some((entry, allow)) = crate::plugins::server_entry(ctx, &name) else { continue };
        let file = if standalone["servers"].get(&name).is_some() { "mcp.json" } else { "plugins.json" };
        let allowed = allow || !crate::plugins::explicitly_allowed(&entry).is_empty();
        if allowed && !entry["unvetted"].as_bool().unwrap_or(false) && older(file) {
            taken.push(entry_of(&root, &request_of(ctx, &name, &entry), "migration", ""));
        }
    }
    if let Some(list) = record["approved"].as_array_mut() {
        list.extend(taken);
    }
    if let Some(list) = record["roots"].as_array_mut() {
        list.push(json!(root));
    }
    let _ = save(&record);
}

fn recorded(ctx: &Ctx, request: &Request) -> bool {
    let (root, hash) = (root_key(ctx), request.hash());
    load().and_then(|r| r["approved"].as_array().map(|l| l.iter().any(|a| a["root"] == root.as_str() && a["name"] == request.name.as_str() && a["hash"] == hash.as_str())))
        .unwrap_or(false)
}

/// The gate of every start: `mcpclient` and the server list of the claude command call it.
pub fn check(ctx: &Ctx, name: &str, entry: &Value) -> Result<(), String> {
    if !active() {
        return Ok(());
    }
    adopt(ctx);
    if recorded(ctx, &request_of(ctx, name, entry)) {
        return Ok(());
    }
    Err(format!("NOT started. MCP server {name} is not confirmed. The person approves it on the Laertes website and confirms it in Penelope \
                 (Connect MCP server, or `penelope mcp connect {name}` in a terminal). A changed command, address or variable name needs a new approval."))
}

pub fn is_approved(ctx: &Ctx, name: &str) -> bool {
    crate::plugins::server_entry(ctx, name).is_some_and(|(entry, _)| check(ctx, name, &entry).is_ok())
}

/// The approval of the website for one request. Only `poll_grant` builds it.
#[derive(Clone, Debug, PartialEq)]
pub struct Grant {
    request: Request,
    approval_id: String,
    granted: Instant,
}

impl Grant {
    pub fn request(&self) -> &Request {
        &self.request
    }
}

/// The confirmation in the harness. Call it only from a button or a typed answer of the person.
pub fn confirm(ctx: &Ctx, grant: Grant) -> Result<(), String> {
    if grant.granted.elapsed() > Duration::from_secs(GRANT_SECS) {
        return Err("NOT connected. The approval of the website is older than 10 minutes. Start again.".to_string());
    }
    let name = grant.request.name.clone();
    if request(ctx, &name)?.hash() != grant.request.hash() {
        return Err(format!("NOT connected. The configuration of {name} changed after the approval. Start again."));
    }
    adopt(ctx);
    let root = root_key(ctx);
    let mut record = load().unwrap_or_else(|| json!({"since": 0, "roots": [root.clone()], "approved": []}));
    let list = record["approved"].as_array_mut().ok_or("the approval record is damaged")?;
    list.retain(|a| !(a["root"] == root.as_str() && a["name"] == name.as_str()));
    list.push(entry_of(&root, &grant.request, "website", &grant.approval_id));
    save(&record)
}

/// Drops the approval of a removed server: the same name needs a new one.
pub fn forget(ctx: &Ctx, name: &str) {
    let root = root_key(ctx);
    let Some(mut record) = load() else { return };
    if let Some(list) = record["approved"].as_array_mut() {
        list.retain(|a| !(a["root"] == root.as_str() && a["name"] == name));
    }
    let _ = save(&record);
}

/* ---------- the website ---------- */

#[derive(Clone, Debug, PartialEq)]
pub struct McpApprovalSpec {
    pub action: String, // "allow" | "trust" | "add_allow"
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub url: String,
    pub env_names: Vec<String>,
    pub toolscan_summary: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct McpChallengeStart {
    pub challenge_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub payload_sha256: String,
    pub interval: u64,
    pub expires_in: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum McpChallengePoll {
    Pending,
    SlowDown(u64),
    Approved { approval_id: String, payload_sha256: String },
    Denied,
    Expired,
    Error(String),
}

/// Canonical SHA-256 matching Django `accounts.mcp_approval.canonical_payload_sha256`. `env_names` is left out when
/// empty, so a server that does not know the field agrees for every server without variables.
pub fn mcp_payload_sha256(spec: &McpApprovalSpec) -> String {
    let mut canonical = json!({"action": spec.action, "args": spec.args, "command": spec.command, "name": spec.name, "url": spec.url});
    if !spec.env_names.is_empty() {
        canonical["env_names"] = json!(spec.env_names);
    }
    sha256_hex(&canonical)
}

const UNREACHABLE: &str = "The Laertes website is not reachable. Nothing new is connected.";

fn post(url: &str, token: &str, body: Value) -> Result<(u16, Value), String> {
    match crate::net::agent(15).post(url).set("Authorization", &format!("Bearer {}", token.trim())).send_json(body) {
        Ok(r) => Ok((r.status(), r.into_json().unwrap_or(Value::Null))),
        Err(ureq::Error::Status(code, r)) => Ok((code, r.into_json().unwrap_or(Value::Null))),
        Err(e) => Err(format!("{UNREACHABLE} ({})", e.kind())),
    }
}

fn http_error(status: u16, value: &Value) -> String {
    match status {
        401 => "The website does not know this sign-in any more. Sign in again.".to_string(),
        404 => "The website cannot approve MCP servers yet. Nothing new is connected.".to_string(),
        500.. => format!("{UNREACHABLE} (status {status})"),
        _ => value["error_description"].as_str().or_else(|| value["error"].as_str()).map(str::to_string).unwrap_or_else(|| format!("The website answered {status}.")),
    }
}

/// Opens a challenge on the website. The caller has checked that `site` is the Laertes server.
pub fn start_mcp_approval(site: &str, bearer_token: &str, spec: &McpApprovalSpec) -> Result<McpChallengeStart, String> {
    let base = crate::cloud::check_url(site)?;
    if bearer_token.trim().is_empty() {
        return Err("Sign in to your Laertes account first.".into());
    }
    let payload_sha256 = mcp_payload_sha256(spec);
    let mut body = json!({"action": spec.action, "name": spec.name, "command": spec.command, "args": spec.args, "url": spec.url,
                          "payload_sha256": payload_sha256, "toolscan_summary": spec.toolscan_summary});
    if !spec.env_names.is_empty() {
        body["env_names"] = json!(spec.env_names);
    }
    let (status, value) = post(&format!("{base}/api/desktop/mcp/challenge"), bearer_token, body)?;
    if status != 200 {
        return Err(http_error(status, &value));
    }
    let field = |k: &str| value[k].as_str().unwrap_or("").to_string();
    let (challenge_code, user_code, verification_uri) = (field("challenge_code"), field("user_code"), field("verification_uri"));
    if challenge_code.is_empty() || user_code.is_empty() || verification_uri.is_empty() {
        return Err("Unvollständige MCP-Verifizierungs-Challenge vom Server.".into());
    }
    if field("payload_sha256") != payload_sha256 {
        return Err("SHA-256-Abweichung in der Server-Challenge (abgebrochen).".into());
    }
    let base_url = url::Url::parse(&base).map_err(|e| e.to_string())?;
    let verify = url::Url::parse(&verification_uri).map_err(|_| "Ungültige Bestätigungs-URL vom Server.".to_string())?;
    if !matches!(verify.scheme(), "http" | "https") || verify.origin() != base_url.origin() {
        return Err("Bestätigungsseite liegt auf einer fremden Origin (abgebrochen).".into());
    }
    if !verify.username().is_empty() || verify.password().is_some() {
        return Err("Bestätigungsseite enthält Zugangsdaten (abgebrochen).".into());
    }
    Ok(McpChallengeStart {
        challenge_code,
        user_code,
        verification_uri,
        payload_sha256,
        interval: value["interval"].as_u64().unwrap_or(3).max(1),
        expires_in: value["expires_in"].as_u64().unwrap_or(600).max(60),
    })
}

pub fn poll_mcp_approval(site: &str, bearer_token: &str, challenge_code: &str) -> McpChallengePoll {
    let answer = crate::cloud::check_url(site).and_then(|base| post(&format!("{base}/api/desktop/mcp/poll"), bearer_token, json!({"challenge_code": challenge_code})));
    let (status, value) = match answer {
        Ok(v) => v,
        Err(e) => return McpChallengePoll::Error(e),
    };
    if status == 200 && value["state"].as_str() == Some("approved") {
        let approval_id = value["approval_id"].as_str().unwrap_or("").to_string();
        let payload_sha256 = value["payload_sha256"].as_str().unwrap_or("").to_string();
        if payload_sha256.len() != 64 {
            return McpChallengePoll::Error("Server lieferte keinen gültigen Bestätigungs-Hash.".into());
        }
        return McpChallengePoll::Approved { approval_id, payload_sha256 };
    }
    match value["error"].as_str().unwrap_or("") {
        "authorization_pending" => McpChallengePoll::Pending,
        "slow_down" => McpChallengePoll::SlowDown(value["interval"].as_u64().unwrap_or(5).max(1)),
        "access_denied" => McpChallengePoll::Denied,
        "expired_token" => McpChallengePoll::Expired,
        _ => McpChallengePoll::Error(http_error(status, &value)),
    }
}

/// `poll_mcp_approval` for one request: an approval of exactly this payload becomes a `Grant`.
pub enum Step {
    Waiting(McpChallengePoll),
    Granted(Grant),
}

pub fn poll_grant(site: &str, token: &str, start: &McpChallengeStart, request: &Request) -> Result<Step, String> {
    match poll_mcp_approval(site, token, &start.challenge_code) {
        McpChallengePoll::Approved { approval_id, payload_sha256 } => {
            if payload_sha256 != start.payload_sha256 {
                return Err("NOT connected. The website approved another configuration.".to_string());
            }
            Ok(Step::Granted(Grant { request: request.clone(), approval_id, granted: Instant::now() }))
        }
        other => Ok(Step::Waiting(other)),
    }
}

#[cfg(test)]
mod tests;
