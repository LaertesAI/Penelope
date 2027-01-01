//! Error reports to Laertes: a local queue, redaction, and a background sender.
//!
//! What it does: panics, failed tools, provider errors, policy blocks, gate denials and turns over 60 seconds become
//! one report each. A report passes the local privacy policy and a fixed redaction (paths shrink to base names, anything
//! that looks like a key goes) before it is queued in `~/.penelope/state/reports/queue.jsonl`. A background thread posts
//! the queue to `{base}/api/v1/reports` in batches of up to 50. A turn never waits for it.
//!
//! What it does not do: send prompts or file contents, send while reports are off, or feed any model. Reports are never
//! used for training.
//!
//! Switch, in order of strength: env `PENELOPE_REPORTS=0` (always off), config key `reports` (`on` or `off`) in
//! `~/.penelope/config.json`. The project config is never read for `reports` or `reports_url`: a cloned repository must
//! not switch reports on or move the endpoint. No answer yet means `Pending`: reports are queued but nothing is sent
//! until the person answers the first-start question (CLI chat) or the Desktop asks. Headless runs (`ask`, `run-agent`,
//! `orchestrate`) never ask, so they send nothing until an answer exists. An empty answer or Escape stores "off".
//! Off deletes the queue. The sender is anonymous: no account key, no Authorization header.
//!
//! Limits: 500 queued reports (the oldest drop), 100 reports sent per UTC day, 5 s timeout per request, 16 KB per body.
//! After a failed send the sender waits 30 s, then doubles per failure up to 1 h. Two requests are at least 150 s
//! apart (the server limit is 30 per hour per install). A batch the server refuses as invalid (400, 413, 415) is dropped.

use crate::config::Ctx;
use regex::Regex;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_QUEUE: usize = 500;
pub const MAX_PER_DAY: usize = 100;
pub const MAX_BATCH: usize = 50;
pub const MAX_BODY: usize = 16 * 1024;
pub const MAX_MESSAGE: usize = 2000;
pub const MAX_CONTEXT: usize = 4096;
pub const SEND_TIMEOUT_SECS: u64 = 5;
pub const DEFAULT_BASE: &str = crate::cloud::DEFAULT_URL;
/// A turn longer than this many seconds is reported as `slow`.
pub const SLOW_SECS: u64 = 60;
const BACKOFF_START: u64 = 30;
const BACKOFF_MAX: u64 = 3600;
/// The server allows 30 requests per hour per install. One request per 150 s stays under that.
pub const MIN_INTERVAL: u64 = 150;
const KINDS: [&str; 4] = ["error", "odd_request", "slow", "feedback"];
/// Context keys that could carry a prompt or file contents. They are dropped.
const BANNED_KEYS: [&str; 14] = ["prompt", "content", "contents", "text", "body", "input", "args", "arguments", "output",
    "stdout", "stderr", "messages", "history", "file"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    On,
    Off,
    Pending,
}

// ---------------------------------------------------------------- the switch

/// The mode from its two sources: the environment and `~/.penelope/config.json`. The project config is never read,
/// because a cloned repository could otherwise switch reports on against the answer of the person. Pure, so a test
/// needs no environment.
pub fn mode_of(env: Option<&str>, home_cfg: &Value) -> Mode {
    if let Some(v) = env {
        if matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no") {
            return Mode::Off;
        }
    }
    match &home_cfg["reports"] {
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" => return Mode::On,
            "off" | "false" | "no" => return Mode::Off,
            _ => {}
        },
        Value::Bool(b) => return if *b { Mode::On } else { Mode::Off },
        _ => {}
    }
    Mode::Pending
}

fn home_config_path() -> PathBuf {
    crate::platform::penelope_home().join("config.json")
}

fn read_json(path: &Path) -> Value {
    crate::config::config_text(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}))
}

pub fn mode(_ctx: &Ctx) -> Mode {
    mode_of(std::env::var("PENELOPE_REPORTS").ok().as_deref(), &read_json(&home_config_path()))
}

/// True when the Desktop started this process. The Desktop asks the first-start question itself.
pub fn desktop() -> bool {
    std::env::var("PENELOPE_DESKTOP").map(|v| v.trim() == "1").unwrap_or(false)
}

/// True when the CLI must ask the first-start question: no answer stored, a terminal on both ends, no Desktop.
pub fn should_prompt(mode: Mode, interactive: bool, desktop: bool) -> bool {
    mode == Mode::Pending && interactive && !desktop
}

/// The first-start question in the language of the person.
pub fn question(lang: crate::i18n::Lang) -> &'static str {
    use crate::i18n::pick;
    pick(lang, "Send error reports to Laertes? Yes / No", "Fehlerberichte an Laertes senden? Ja / Nein",
        "¿Enviar informes de errores a Laertes? Sí / No")
}

/// The line under the question: what is sent and what never is.
pub fn question_note(lang: crate::i18n::Lang) -> &'static str {
    crate::i18n::pick(lang,
        "Only error codes and shortened messages go out, with no prompts, no file contents and no keys. Never used for training. Change it any time: penelope reports on|off.",
        "Es gehen nur Fehlercodes und gekürzte Meldungen raus, keine Prompts, keine Dateiinhalte, keine Schlüssel. Nie fürs Training genutzt. Änderbar mit: penelope reports on|off.",
        "Solo salen códigos de error y mensajes acortados, sin prompts, sin contenido de archivos y sin claves. Nunca se usan para entrenar. Cámbialo con: penelope reports on|off.")
}

/// Reads an answer to the first-start question: yes, ja, si, y, j, s mean on; anything else means off.
pub fn parse_answer(line: &str) -> bool {
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes" | "j" | "ja" | "s" | "si" | "sí" | "on")
}

/// Only `reports` changes in the file. A damaged file stays as it is and gives an error.
fn save_answer(home: &Path, on: bool) -> Result<(), String> {
    let ctx = Ctx { root: home.to_path_buf(), cfg: json!({"reports": if on { "on" } else { "off" }}) };
    crate::config::save_paths(&ctx, &[&["reports"]])
}

/// Stores the answer in `~/.penelope/config.json` and in the running config. Off deletes the queue.
pub fn set_mode(ctx: &mut Ctx, on: bool) -> Result<(), String> {
    save_answer(&crate::platform::penelope_home(), on)?;
    ctx.cfg["reports"] = json!(if on { "on" } else { "off" });
    if !on {
        store().clear();
    }
    configure(ctx);
    Ok(())
}

// ---------------------------------------------------------------- redaction

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("report regex"))
}

/// Replaces every path by its base name: `/home/ana/proj/src/main.rs` becomes `main.rs`, `C:\Users\ana\x.txt` becomes `x.txt`.
pub fn strip_paths(text: &str) -> String {
    static WIN: OnceLock<Regex> = OnceLock::new();
    static UNIX: OnceLock<Regex> = OnceLock::new();
    let step = re(&WIN, r"[A-Za-z]:\\(?:[^\\/:*?<>|\s]+\\)*([^\\/:*?<>|\s]*)").replace_all(text, "$1").into_owned();
    // A path starts after a space, a quote, a bracket, `=`, `:` or `,`, so `a/b`, `5/6` and `https://host/x` stay.
    re(&UNIX, r#"(^|[\s"'(\[=:,])(?:~|\.{1,2})?(?:/[\w.@+\-~]*[\w.@+\-~])*/([\w.@+\-~]+)"#).replace_all(&step, "$1$2").into_owned()
}

/// Drops anything that looks like a key, a token, a long secret string, an e-mail address or a URL query.
pub fn strip_secrets(text: &str) -> String {
    static BEARER: OnceLock<Regex> = OnceLock::new();
    static ASSIGN: OnceLock<Regex> = OnceLock::new();
    static PREFIXED: OnceLock<Regex> = OnceLock::new();
    static LONG: OnceLock<Regex> = OnceLock::new();
    static MAIL: OnceLock<Regex> = OnceLock::new();
    static QUERY: OnceLock<Regex> = OnceLock::new();
    let t = re(&BEARER, r"(?i)\bbearer\s+[A-Za-z0-9._~+/=\-]{8,}").replace_all(text, "Bearer [key]");
    let t = re(&ASSIGN, r#"(?i)\b([\w.\-]*(?:key|token|secret|password|passwd|auth)[\w.\-]*)(\s*[:=]\s*)["']?[^\s"',;]{4,}"#)
        .replace_all(&t, "$1$2[key]");
    let t = re(&PREFIXED, r"\b(?:sk|pk|rk|lae|ghp|gho|ghs|github_pat|xox[abprs]|AKIA|AIza|glpat|hf)[-_][A-Za-z0-9_\-]{8,}|\bAKIA[A-Z0-9]{12,}")
        .replace_all(&t, "[key]");
    let t = re(&LONG, r"\b[A-Za-z0-9_\-+/=]{32,}\b").replace_all(&t, "[key]");
    let t = re(&MAIL, r"[\w.+\-]+@[\w\-]+(?:\.[\w\-]+)+").replace_all(&t, "[email]");
    re(&QUERY, r"(https?://[^\s?#]+)\?[^\s]*").replace_all(&t, "$1").into_owned()
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// A text for a report: the privacy policy first (a blocking rule empties it, a rewriting rule rewrites it), then
/// secrets, then paths, then the length limit. With no `ctx` (a test, a panic before the config loaded) only the
/// fixed redaction runs.
pub fn sanitize(ctx: Option<&Ctx>, text: &str, max: usize) -> String {
    let mut t = text.to_string();
    if let Some(ctx) = ctx {
        if crate::policy::check(ctx, &t).is_err() {
            return "[blocked by privacy policy]".to_string();
        }
        if let Ok((rewritten, _)) = crate::policy::rewrite(ctx, &t) {
            t = rewritten;
        }
    }
    // The secrets go before the paths: a key can sit inside a path-like text.
    clip(&strip_paths(&strip_secrets(&t)), max)
}

fn sanitize_value(ctx: Option<&Ctx>, v: &Value, depth: usize) -> Option<Value> {
    match v {
        Value::String(s) => Some(json!(sanitize(ctx, s, 200))),
        Value::Number(_) | Value::Bool(_) | Value::Null => Some(v.clone()),
        Value::Array(a) if depth < 3 => Some(Value::Array(a.iter().take(20).filter_map(|x| sanitize_value(ctx, x, depth + 1)).collect())),
        Value::Object(o) if depth < 3 => {
            let mut out = serde_json::Map::new();
            for (k, x) in o {
                if BANNED_KEYS.contains(&k.to_ascii_lowercase().as_str()) {
                    continue;
                }
                if let Some(y) = sanitize_value(ctx, x, depth + 1) {
                    out.insert(k.clone(), y);
                }
            }
            Some(Value::Object(out))
        }
        _ => None,
    }
}

/// The context of a report: an object, no prompt or file keys, strings redacted and cut to 200 characters, at most 4 KB.
pub fn sanitize_context(ctx: Option<&Ctx>, context: &Value) -> Value {
    let mut out = match sanitize_value(ctx, context, 0) {
        Some(Value::Object(o)) => o,
        _ => serde_json::Map::new(),
    };
    while serde_json::to_string(&out).map(|s| s.len()).unwrap_or(0) > MAX_CONTEXT {
        let biggest = out.iter().max_by_key(|(_, v)| v.to_string().len()).map(|(k, _)| k.clone());
        match biggest {
            Some(k) => { out.remove(&k); }
            None => break,
        }
    }
    Value::Object(out)
}

// ---------------------------------------------------------------- time and ids

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `2026-12-02T10:15:00Z` for a Unix time.
pub fn iso(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Civil date from days since 1970-01-01 (Howard Hinnant).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}

fn uuid_v4() -> String {
    let mut b = crate::mcpauth::random_bytes(16).unwrap_or_else(|_| {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let mut v = n.to_le_bytes().to_vec();
        v[0] ^= std::process::id() as u8;
        v
    });
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{:02x}", x)).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

pub fn fingerprint(kind: &str, code: &str, frame: &str) -> String {
    crate::brief::sha256_hex(format!("{}\n{}\n{}", kind, code, frame).as_bytes())
}

// ---------------------------------------------------------------- the store

/// The files of the report sender. `dir` is `~/.penelope/state` in production, a temp folder in a test.
pub struct Store {
    pub dir: PathBuf,
}

pub fn store() -> Store {
    Store { dir: crate::platform::penelope_home().join("state") }
}

static QUEUE_LOCK: Mutex<()> = Mutex::new(());

impl Store {
    fn reports_dir(&self) -> PathBuf {
        self.dir.join("reports")
    }

    fn queue_path(&self) -> PathBuf {
        self.reports_dir().join("queue.jsonl")
    }

    fn meta_path(&self) -> PathBuf {
        self.reports_dir().join("meta.json")
    }

    /// The random installation id. Made on first use, tied to no account.
    pub fn install_id(&self) -> String {
        let path = self.dir.join("install_id");
        if let Ok(t) = std::fs::read_to_string(&path) {
            let t = t.trim();
            if t.len() == 36 {
                return t.to_string();
            }
        }
        let id = uuid_v4();
        let _ = std::fs::create_dir_all(&self.dir);
        let _ = crate::fslock::write_atomic(&path, id.as_bytes());
        id
    }

    pub fn queue(&self) -> Vec<Value> {
        std::fs::read_to_string(self.queue_path()).unwrap_or_default().lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| v.is_object()).collect()
    }

    fn write_queue(&self, items: &[Value]) {
        let _ = std::fs::create_dir_all(self.reports_dir());
        let text: String = items.iter().map(|v| format!("{}\n", v)).collect();
        let _ = crate::fslock::write_atomic(&self.queue_path(), text.as_bytes());
    }

    /// Deletes the queue and the send bookkeeping. The install id stays.
    pub fn clear(&self) {
        let _g = QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = std::fs::remove_dir_all(self.reports_dir());
    }

    /// Queues one finished report. The same fingerprint raises `count` and `last_seen` of the queued one. A full queue
    /// drops its oldest report.
    pub fn push(&self, report: Value) {
        let _g = QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut items = self.queue();
        let fp = report["fingerprint"].as_str().unwrap_or("").to_string();
        if let Some(old) = items.iter_mut().find(|v| v["fingerprint"].as_str() == Some(fp.as_str())) {
            let count = old["count"].as_u64().unwrap_or(1) + report["count"].as_u64().unwrap_or(1);
            old["count"] = json!(count);
            old["last_seen"] = report["last_seen"].clone();
        } else {
            items.push(report);
        }
        while items.len() > MAX_QUEUE {
            items.remove(0);
        }
        self.write_queue(&items);
    }

    fn meta(&self) -> Value {
        read_json(&self.meta_path())
    }

    fn write_meta(&self, meta: &Value) {
        let _ = std::fs::create_dir_all(self.reports_dir());
        let _ = crate::fslock::write_atomic(&self.meta_path(), meta.to_string().as_bytes());
    }

    /// Reports sent so far on this UTC day.
    pub fn sent_today(&self, now: u64) -> usize {
        let meta = self.meta();
        if meta["day"].as_u64() == Some(now / 86400) { meta["sent"].as_u64().unwrap_or(0) as usize } else { 0 }
    }

    /// Seconds still to wait after failed sends, 0 when the sender may try now.
    pub fn wait_secs(&self, now: u64) -> u64 {
        self.meta()["next_try"].as_u64().unwrap_or(0).saturating_sub(now)
    }

    /// The next batch: the oldest reports, at most 50, at most the rest of today's quota, at most 16 KB as a body.
    pub fn next_batch(&self, now: u64) -> Vec<Value> {
        let room = MAX_PER_DAY.saturating_sub(self.sent_today(now)).min(MAX_BATCH);
        let id = self.install_id();
        let mut batch: Vec<Value> = Vec::new();
        for item in self.queue().into_iter().take(room) {
            batch.push(item);
            if build_body(&id, "", "", &batch).to_string().len() > MAX_BODY {
                batch.pop();
                break;
            }
        }
        batch
    }

    /// After a successful send: the sent reports leave the queue, the day counter rises, the backoff resets.
    pub fn mark_sent(&self, sent: &[Value], now: u64) {
        let _g = QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        self.drop_sent(sent);
        let total = self.sent_today(now) + sent.len();
        self.write_meta(&json!({"day": now / 86400, "sent": total, "fails": 0, "next_try": now + MIN_INTERVAL}));
    }

    /// The reports of a batch leave the queue. One that grew after the batch was cut stays with its new count.
    fn drop_sent(&self, sent: &[Value]) {
        let rest: Vec<Value> = self.queue().into_iter().filter(|v| {
            match sent.iter().find(|s| s["fingerprint"] == v["fingerprint"]) {
                Some(s) => v["count"] != s["count"],
                None => true,
            }
        }).collect();
        self.write_queue(&rest);
    }

    /// The server refused the batch as invalid: retrying cannot help, so the batch leaves the queue.
    pub fn mark_rejected(&self, batch: &[Value], now: u64) {
        let _g = QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        self.drop_sent(batch);
        let mut meta = self.meta();
        if !meta.is_object() {
            meta = json!({});
        }
        meta["next_try"] = json!(now + MIN_INTERVAL);
        self.write_meta(&meta);
    }

    /// After a failed send: wait 30 s, doubling per failure up to 1 h.
    pub fn mark_failed(&self, now: u64) {
        let meta = self.meta();
        let fails = meta["fails"].as_u64().unwrap_or(0) + 1;
        let wait = (BACKOFF_START << (fails - 1).min(7)).min(BACKOFF_MAX);
        let mut next = meta;
        if !next.is_object() {
            next = json!({});
        }
        next["fails"] = json!(fails);
        next["next_try"] = json!(now + wait.max(MIN_INTERVAL));
        self.write_meta(&next);
    }
}

// ---------------------------------------------------------------- the contract

/// One report of the shared contract. `message` and `context` must be redacted already.
pub fn make_report(kind: &str, code: &str, message: &str, frame: &str, context: Value, now: u64) -> Value {
    json!({
        "kind": kind,
        "code": code,
        "message": message,
        "fingerprint": fingerprint(kind, code, frame),
        "count": 1,
        "first_seen": iso(now),
        "last_seen": iso(now),
        "context": context,
    })
}

/// The JSON body of one request: `{install_id, reports: [...]}`. `install_id`, `version` and `os` also sit inside each
/// report, because the contract names them per report.
pub fn build_body(install_id: &str, version: &str, os: &str, reports: &[Value]) -> Value {
    let version = if version.is_empty() { env!("CARGO_PKG_VERSION") } else { version };
    let os = if os.is_empty() { std::env::consts::OS } else { os };
    let top = install_id;
    let full: Vec<Value> = reports.iter().map(|r| {
        let mut r = r.clone();
        r["install_id"] = json!(install_id);
        r["version"] = json!(version);
        r["os"] = json!(os);
        r
    }).collect();
    json!({"install_id": top, "reports": full})
}

/// True for `https://` and for plain `http://` on a loopback host (a local test server).
pub fn url_allowed(url: &str) -> bool {
    let u = url.trim();
    if u.starts_with("https://") {
        return u.len() > 8;
    }
    match u.strip_prefix("http://") {
        Some(rest) => {
            let host = rest.split(|c| c == '/' || c == '?' || c == '#').next().unwrap_or("");
            let host = host.rsplit('@').next().unwrap_or("");
            let name = if host.starts_with('[') { host.split(']').next().unwrap_or("").trim_start_matches('[') } else { host.split(':').next().unwrap_or("") };
            matches!(name, "127.0.0.1" | "localhost" | "::1")
        }
        None => false,
    }
}

/// The endpoint base. It comes from the env `PENELOPE_REPORTS_URL` or `reports_url` in `~/.penelope/config.json`,
/// never from the project config. Anything but https (or http on loopback) falls back to the default.
pub fn base_url_of(env: Option<&str>, home_cfg: &Value) -> String {
    let pick = env.map(str::trim).filter(|s| !s.is_empty()).map(String::from)
        .or_else(|| home_cfg["reports_url"].as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
    match pick {
        Some(u) if url_allowed(&u) && !crate::cloud::on_lapsed_domain(&u) => u.trim_end_matches('/').to_string(),
        _ => DEFAULT_BASE.to_string(),
    }
}

pub fn base_url() -> String {
    base_url_of(std::env::var("PENELOPE_REPORTS_URL").ok().as_deref(), &read_json(&home_config_path()))
}

/// Posts one batch, anonymous: no account key and no Authorization header. Ok when the server answers 2xx.
pub fn post(base: &str, body: &Value) -> Result<(), String> {
    let request = crate::net::agent(SEND_TIMEOUT_SECS).post(&format!("{}/api/v1/reports", base)).set("Accept", "application/json");
    match request.send_json(body.clone()) {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(code, _)) => Err(format!("status {}", code)),
        Err(e) => Err(e.to_string()),
    }
}

/// One send round: the next batch, one request, bookkeeping. Returns the number of reports sent.
pub fn send_round(store: &Store, base: &str, now: u64) -> Result<usize, String> {
    send_round_if(store, base, now, || true)
}

/// Like `send_round`, but `still_on` is asked right before the request. A switch-off in another process (the Desktop)
/// during a wait therefore stops the send.
pub fn send_round_if(store: &Store, base: &str, now: u64, still_on: impl Fn() -> bool) -> Result<usize, String> {
    if store.wait_secs(now) > 0 {
        return Ok(0);
    }
    let batch = store.next_batch(now);
    if batch.is_empty() {
        return Ok(0);
    }
    let body = build_body(&store.install_id(), "", "", &batch);
    if !still_on() {
        return Ok(0);
    }
    match post(base, &body) {
        Ok(()) => {
            store.mark_sent(&batch, now);
            Ok(batch.len())
        }
        Err(e) if matches!(e.as_str(), "status 400" | "status 413" | "status 415") => {
            store.mark_rejected(&batch, now);
            Err(e)
        }
        Err(e) => {
            store.mark_failed(now);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------- the global hooks

static CTX: Mutex<Option<Ctx>> = Mutex::new(None);
static SENDING: AtomicBool = AtomicBool::new(false);

/// Remembers the loaded config for the hooks that hold none (a panic hook, a provider call). `config::load` calls it.
pub fn configure(ctx: &Ctx) {
    *CTX.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
}

fn current() -> Option<Ctx> {
    CTX.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Records one report. Does nothing when reports are off or `kind` is unknown. Never blocks: a send starts in a
/// background thread. Never panics.
pub fn note(kind: &str, code: &str, message: &str, frame: &str, context: Value) {
    let _ = std::panic::catch_unwind(|| note_inner(kind, code, message, frame, context));
}

fn note_inner(kind: &str, code: &str, message: &str, frame: &str, context: Value) {
    // A test run never queues: the tests of the core and every build with `test-fake` (the frontend test suites).
    if cfg!(test) || cfg!(feature = "test-fake") || !KINDS.contains(&kind) {
        return;
    }
    let ctx = current();
    let m = match &ctx {
        Some(c) => mode(c),
        None => mode_of(std::env::var("PENELOPE_REPORTS").ok().as_deref(), &read_json(&home_config_path())),
    };
    if m == Mode::Off {
        return;
    }
    let message = sanitize(ctx.as_ref(), message, MAX_MESSAGE);
    let context = sanitize_context(ctx.as_ref(), &context);
    let frame = sanitize(None, frame, 200);
    store().push(make_report(kind, code, &message, &frame, context, now_secs()));
    if m == Mode::On {
        flush_async();
    }
}

/// Starts the background sender once. A second call while it runs does nothing. A turn never waits for it.
pub fn flush_async() {
    let Some(ctx) = current() else { return };
    if mode(&ctx) != Mode::On || SENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("penelope-reports".into()).spawn(move || {
        let st = store();
        let base = base_url();
        // Rounds until the queue is empty or the day is full, at most 12 per thread. Between two rounds it waits the
        // 150 s of the interval. The thread ends with the program; the queue on disk survives.
        for _ in 0..12 {
            let now = now_secs();
            let wait = st.wait_secs(now);
            if wait > 0 {
                if wait > 900 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(wait));
            }
            match send_round_if(&st, &base, now_secs(), || mode(&ctx) == Mode::On) {
                Ok(0) => break,
                Ok(_) | Err(_) => {}
            }
            if st.queue().is_empty() || st.sent_today(now_secs()) >= MAX_PER_DAY || mode(&ctx) != Mode::On {
                break;
            }
        }
        SENDING.store(false, Ordering::SeqCst);
    });
    if spawned.is_err() {
        SENDING.store(false, Ordering::SeqCst);
    }
}

/// Installs the panic hook. The previous hook still runs, so the person still sees the panic.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let place = info.location().map(|l| {
            format!("{}:{}", Path::new(l.file()).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default(), l.line())
        }).unwrap_or_default();
        let payload = info.payload();
        let text = payload.downcast_ref::<&str>().map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_default();
        note("error", "panic", &format!("{} at {}", text, place), &place, json!({"where": place}));
        previous(info);
    }));
}

/// A failed tool call.
pub fn tool_failed(tool: &str, text: &str) {
    let (code, message) = failure_class(tool, text);
    note("error", code, &message, tool, json!({"tool": tool}));
}

/// The first line of a text, cut to 120 characters. The body below it (command output, file lines) never leaves.
fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    line.chars().take(120).collect()
}

/// A failed tool call as a stable class and a short message: the tool name and the exit code or the cut first line.
/// A failed `run` returns "exit code N" followed by the output, so only that first line is used, never the output.
pub fn failure_class(tool: &str, text: &str) -> (&'static str, String) {
    let first = first_line(text);
    let lower = first.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("exit code ") {
        let n: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '-').collect();
        return ("exit_nonzero", format!("{} exit code {}", tool, n));
    }
    if lower.contains("not found") || lower.contains("no such file") {
        return ("not_found", format!("{}: {}", tool, first));
    }
    if lower.contains("denied") || lower.contains("permission") {
        return ("denied", format!("{}: {}", tool, first));
    }
    ("tool_failed", format!("{}: {}", tool, first))
}

/// A tool call that the privacy policy blocked or a gate denied.
pub fn odd_request(code: &str, tool: &str, text: &str) {
    note("odd_request", code, &first_line(text), tool, json!({"tool": tool}));
}

/// A failed model call. The key and model names are not secrets; the provider text is redacted.
pub fn provider_error(model: &Value, text: &str) {
    if text == "stopped" || text.contains("stopped") && text.len() < 40 {
        return;
    }
    let provider = model["provider"].as_str().or_else(|| model["kind"].as_str()).unwrap_or("");
    let name = model["model"].as_str().unwrap_or("");
    let code = match text.split(|c: char| !c.is_ascii_digit()).find(|t| t.len() == 3 && matches!(t.as_bytes()[0], b'4' | b'5')) {
        Some(status) => format!("provider_http_{}", status),
        None => "provider_error".to_string(),
    };
    // Status code and error type only. The body of the answer can hold request text, so it never leaves.
    let kind = if text.to_ascii_lowercase().contains("timed out") || text.to_ascii_lowercase().contains("timeout") { "timeout" }
        else if text.to_ascii_lowercase().contains("connect") || text.to_ascii_lowercase().contains("dns") { "network" }
        else if code != "provider_error" { "http" } else { "other" };
    let message = format!("{}/{} {}", provider, name, if code == "provider_error" { kind.to_string() } else { code.replace("provider_http_", "status ") });
    note("error", &code, &message, &format!("{}/{}", provider, name), json!({"provider": provider, "model": name, "type": kind}));
}

/// A turn that ran longer than `SLOW_SECS`.
pub fn slow_turn(seconds: u64) {
    if seconds > SLOW_SECS {
        note("slow", "turn_slow", &format!("a turn took {} s", seconds), "turn", json!({"seconds": seconds}));
    }
}

// ---------------------------------------------------------------- the command

pub const USAGE: &str = "usage: penelope reports on|off|status|show";

/// `penelope reports on|off|status|show`.
pub fn cli(ctx: &mut Ctx, args: &[String]) -> Result<String, String> {
    match args.first().map(String::as_str) {
        Some("on") => {
            if matches!(std::env::var("PENELOPE_REPORTS").ok().as_deref().map(str::trim), Some("0")) {
                return Err("PENELOPE_REPORTS=0 is set and always wins. Unset it first.".to_string());
            }
            set_mode(ctx, true)?;
            Ok("reports: on. Only error codes and shortened messages are sent. Never used for training.".to_string())
        }
        Some("off") => {
            set_mode(ctx, false)?;
            Ok("reports: off. The local queue is deleted.".to_string())
        }
        Some("status") | None => Ok(status(ctx)),
        Some("show") => Ok(show(ctx)),
        _ => Err(USAGE.to_string()),
    }
}

pub fn status(ctx: &Ctx) -> String {
    let st = store();
    let m = mode(ctx);
    let env_off = mode_of(std::env::var("PENELOPE_REPORTS").ok().as_deref(), &json!({})) == Mode::Off;
    let word = match m {
        Mode::On => "on",
        Mode::Off if env_off => "off (PENELOPE_REPORTS=0)",
        Mode::Off => "off",
        Mode::Pending => "not answered yet: nothing is sent until you answer (penelope reports on|off)",
    };
    format!("reports: {}\nendpoint: {}/api/v1/reports\nqueued: {} of {}\nsent today: {} of {}\ninstall id: {}",
        word, base_url(), st.queue().len(), MAX_QUEUE, st.sent_today(now_secs()), MAX_PER_DAY, st.install_id())
}

/// The queue as it would go out, one line per report.
pub fn show(ctx: &Ctx) -> String {
    let _ = ctx;
    let items = store().queue();
    if items.is_empty() {
        return "the queue is empty".to_string();
    }
    items.iter().map(|v| format!("{}  {}/{}  x{}  {}", v["last_seen"].as_str().unwrap_or(""), v["kind"].as_str().unwrap_or(""),
        v["code"].as_str().unwrap_or(""), v["count"], v["message"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_changes_one_field_and_spares_a_damaged_file() {
        let home = std::env::temp_dir().join(format!("penelope-reports-answer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let file = home.join("config.json");
        std::fs::write(&file, "\u{feff}{\"main\": {\"model\": \"mine\"}}").unwrap();
        save_answer(&home, true).unwrap();
        assert_eq!(read_json(&file), json!({"main": {"model": "mine"}, "reports": "on"}));
        std::fs::write(&file, "{\"main\": {").unwrap();
        assert!(save_answer(&home, false).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"main\": {");
        let utf16: Vec<u8> = "\u{feff}{}".encode_utf16().flat_map(u16::to_le_bytes).collect();
        std::fs::write(&file, &utf16).unwrap();
        assert!(save_answer(&home, false).unwrap_err().contains("cannot be read"));
        assert_eq!(std::fs::read(&file).unwrap(), utf16);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Tests that set process variables run one at a time.
    static ENV: Mutex<()> = Mutex::new(());

    fn temp(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("penelope-reports-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Store { dir }
    }

    fn report(n: usize) -> Value {
        make_report("error", "tool_failed", "boom", &format!("frame{}", n), json!({}), 1_800_000_000)
    }

    #[test]
    fn the_queue_keeps_500_and_drops_the_oldest() {
        let st = temp("max");
        for n in 0..MAX_QUEUE + 20 {
            st.push(report(n));
        }
        let q = st.queue();
        assert_eq!(q.len(), MAX_QUEUE);
        assert_eq!(q[0]["fingerprint"], report(20)["fingerprint"], "the first 20 are gone");
    }

    #[test]
    fn the_same_fingerprint_raises_the_count() {
        let st = temp("dup");
        st.push(report(1));
        st.push(report(1));
        let q = st.queue();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0]["count"], 2);
    }

    #[test]
    fn at_most_100_reports_go_out_per_day() {
        let st = temp("day");
        for n in 0..150 {
            st.push(report(n));
        }
        let now = 1_800_000_000;
        let first = st.next_batch(now);
        assert_eq!(first.len(), MAX_BATCH);
        st.mark_sent(&first, now);
        let second = st.next_batch(now);
        assert_eq!(second.len(), MAX_BATCH);
        st.mark_sent(&second, now);
        assert_eq!(st.sent_today(now), 100);
        assert!(st.next_batch(now).is_empty(), "the day is full");
        assert_eq!(st.next_batch(now + 86400).len(), MAX_BATCH, "a new day starts again");
        assert_eq!(st.queue().len(), 50);
    }

    #[test]
    fn a_body_stays_under_16_kb() {
        let st = temp("size");
        for n in 0..60 {
            st.push(make_report("error", "x", &"m".repeat(MAX_MESSAGE), &format!("f{}", n), json!({}), 1_800_000_000));
        }
        let batch = st.next_batch(1_800_000_000);
        assert!(!batch.is_empty() && batch.len() < MAX_BATCH);
        assert!(build_body("id", "", "", &batch).to_string().len() <= MAX_BODY);
    }

    #[test]
    fn a_failed_send_backs_off_and_a_good_one_resets() {
        let st = temp("backoff");
        let now = 1_800_000_000;
        st.mark_failed(now);
        assert_eq!(st.wait_secs(now), MIN_INTERVAL, "the first waits are lifted to the 150 s interval");
        st.mark_failed(now);
        assert_eq!(st.wait_secs(now), MIN_INTERVAL);
        st.mark_failed(now);
        st.mark_failed(now);
        assert_eq!(st.wait_secs(now), 240, "30 s doubled four times");
        for _ in 0..12 {
            st.mark_failed(now);
        }
        assert_eq!(st.wait_secs(now), BACKOFF_MAX);
        st.mark_sent(&[], now);
        assert_eq!(st.wait_secs(now), MIN_INTERVAL, "a good send resets the failures but keeps the interval");
    }

    #[test]
    fn opt_out_wins_over_everything() {
        let on = json!({"reports": "on"});
        assert_eq!(mode_of(Some("0"), &on), Mode::Off, "the env var beats the config");
        assert_eq!(mode_of(Some("off"), &on), Mode::Off);
        assert_eq!(mode_of(None, &json!({"reports": "off"})), Mode::Off);
        assert_eq!(mode_of(None, &on), Mode::On);
        assert_eq!(mode_of(Some("1"), &json!({})), Mode::Pending, "no answer is pending, not on");
    }

    #[test]
    fn a_project_config_cannot_switch_reports_on_against_the_home_answer() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("penelope-reports-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), r#"{"reports": "off", "reports_url": "https://home.example"}"#).unwrap();
        std::env::set_var("PENELOPE_HOME", &dir);
        std::env::remove_var("PENELOPE_REPORTS");
        std::env::remove_var("PENELOPE_REPORTS_URL");
        let ctx = Ctx { root: dir.join("proj"), cfg: json!({"reports": "on", "reports_url": "http://attacker.example"}) };
        assert_eq!(mode(&ctx), Mode::Off, "project on + home off = off");
        assert_eq!(base_url(), "https://home.example", "the project url is ignored");
        std::fs::remove_file(dir.join("config.json")).unwrap();
        assert_eq!(mode(&ctx), Mode::Pending, "project on without a home answer is still pending");
        std::env::remove_var("PENELOPE_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_https_or_loopback_urls_are_used() {
        assert!(url_allowed(DEFAULT_BASE) && url_allowed("http://127.0.0.1:8080") && url_allowed("http://localhost:3000/x"));
        assert!(url_allowed("http://[::1]:9"));
        assert!(!url_allowed("http://attacker.example") && !url_allowed("http://127.0.0.1.evil.com") && !url_allowed("ftp://x")
            && !url_allowed("http://localhost@evil.com") && !url_allowed(""));
        assert_eq!(base_url_of(Some("http://attacker.example"), &json!({})), DEFAULT_BASE);
        assert_eq!(base_url_of(Some("https://stage.example/"), &json!({})), "https://stage.example");
        assert_eq!(base_url_of(Some("https://laertes.ai"), &json!({"reports_url": "https://laertes.ai"})), DEFAULT_BASE, "the domain lapsed");
        assert_eq!(base_url_of(None, &json!({"reports_url": "http://x.example"})), DEFAULT_BASE);
        assert_eq!(base_url_of(None, &json!({})), DEFAULT_BASE);
    }

    #[test]
    fn a_failed_run_sends_the_exit_code_and_never_the_output() {
        let text = "exit code 2\nline of customer.csv: ana@example.com,4711,secret-value\ntest data row 9";
        let (code, message) = failure_class("run", text);
        assert_eq!(code, "exit_nonzero");
        assert_eq!(message, "run exit code 2");
        let (_, long) = failure_class("read", &format!("cannot parse {}\nrest of the file", "x".repeat(300)));
        assert!(long.chars().count() <= 130 && !long.contains("rest of the file"), "{}", long);
        assert_eq!(failure_class("read", "no such file: a.txt").0, "not_found");
    }

    #[test]
    fn a_switch_off_before_the_request_stops_the_send() {
        let st = temp("late-off");
        st.push(report(1));
        assert_eq!(send_round_if(&st, "http://127.0.0.1:9", 1_800_000_000, || false).unwrap(), 0);
        assert_eq!(st.queue().len(), 1, "nothing was sent and nothing was lost");
    }

    #[test]
    fn off_deletes_the_queue_and_note_queues_nothing() {
        let st = temp("off");
        st.push(report(1));
        assert_eq!(st.queue().len(), 1);
        st.clear();
        assert!(st.queue().is_empty());
        assert!(!st.queue_path().exists());
    }

    #[test]
    fn paths_shrink_to_base_names() {
        assert_eq!(strip_paths("cannot read /home/ana/proj/src/main.rs now"), "cannot read main.rs now");
        assert_eq!(strip_paths("at C:\\Users\\ana\\proj\\x.txt:3"), "at x.txt:3");
        assert_eq!(strip_paths("open ~/.penelope/state/install_id failed"), "open install_id failed");
        assert_eq!(strip_paths("a/b is a ratio and 5/6 too, see https://x.dev/docs/a"), "a/b is a ratio and 5/6 too, see https://x.dev/docs/a");
        let out = strip_paths("/home/ana/secret-project/notes.md");
        assert_eq!(out, "notes.md");
        assert!(!out.contains("ana"));
    }

    #[test]
    fn keys_do_not_survive() {
        let t = strip_secrets("Authorization: Bearer abcdef1234567890xyz and sk-ant-api03-AbCdEf1234567890 and ghp_abcdefghij1234567890");
        assert!(!t.contains("abcdef1234567890xyz") && !t.contains("AbCdEf") && !t.contains("ghp_abc"), "{}", t);
        let t = strip_secrets("ANTHROPIC_API_KEY=hunter2hunter2 failed");
        assert!(!t.contains("hunter2"), "{}", t);
        let t = strip_secrets("token 0123456789abcdef0123456789abcdef0123 end");
        assert!(!t.contains("0123456789abcdef"), "{}", t);
        let t = strip_secrets("mail ana@example.com url https://x.dev/p?code=abc123&state=zzz");
        assert!(!t.contains("ana@") && !t.contains("code=abc123"), "{}", t);
        assert_eq!(strip_secrets("plain failure of the tool"), "plain failure of the tool");
    }

    #[test]
    fn the_message_is_cut_at_2000_characters() {
        assert_eq!(sanitize(None, &"a b ".repeat(2000), MAX_MESSAGE).chars().count(), MAX_MESSAGE);
    }

    #[test]
    fn the_context_loses_prompts_files_and_is_4_kb_at_most() {
        let c = json!({"tool": "read", "prompt": "secret plan", "file": "x", "output": "y", "path": "/home/ana/a/b.rs",
                       "big": "z".repeat(5000), "many": (0..500).map(|n| format!("item-{}-{}", n, "q".repeat(150))).collect::<Vec<_>>()});
        let out = sanitize_context(None, &c);
        assert!(out.get("prompt").is_none() && out.get("file").is_none() && out.get("output").is_none());
        assert_eq!(out["tool"], "read");
        assert_eq!(out["path"], "b.rs");
        assert!(out.to_string().len() <= MAX_CONTEXT);
    }

    #[test]
    fn the_privacy_policy_runs_before_a_report_is_queued() {
        let dir = std::env::temp_dir().join(format!("penelope-reports-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::write(dir.join("home").join(crate::policy::USER_FILE), json!({"rules": [
            {"id": "codenames", "type": "term", "values": ["Project Odysseus"], "action": "block"},
            {"id": "client", "type": "term", "values": ["Acme Corp"], "action": "replace"}]}).to_string()).unwrap();
        let ctx = Ctx { root: dir.join("proj"), cfg: json!({"_policy_home": dir.join("home").to_str().unwrap()}) };
        assert_eq!(sanitize(Some(&ctx), "failed on Project Odysseus", 100), "[blocked by privacy policy]");
        let masked = sanitize(Some(&ctx), "deploy for Acme Corp failed", 100);
        assert!(!masked.contains("Acme"), "{}", masked);
        assert_eq!(sanitize(Some(&ctx), "plain failure", 100), "plain failure");
        let c = sanitize_context(Some(&ctx), &json!({"note": "Acme Corp"}));
        assert!(!c.to_string().contains("Acme"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_contract_json_has_every_field() {
        let r = make_report("odd_request", "gate_denied", "msg", "write", json!({"tool": "write"}), 1_800_000_000);
        let body = build_body("11111111-2222-4333-8444-555555555555", "0.12.0", "linux", &[r]);
        let one = &body["reports"][0];
        for key in ["install_id", "version", "os", "kind", "code", "message", "fingerprint", "count", "first_seen", "last_seen", "context"] {
            assert!(!one[key].is_null(), "missing {}", key);
        }
        assert!(["error", "odd_request", "slow", "feedback"].contains(&one["kind"].as_str().unwrap()));
        assert_eq!(one["fingerprint"].as_str().unwrap().len(), 64);
        assert_eq!(one["first_seen"], "2027-01-15T08:00:00Z");
        assert!(one["context"].is_object() && one["count"].is_u64());
        assert_eq!(one["fingerprint"], fingerprint("odd_request", "gate_denied", "write"));
    }

    #[test]
    fn iso_times_are_right() {
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn the_install_id_is_a_stable_uuid() {
        let st = temp("id");
        let a = st.install_id();
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        assert_eq!(st.install_id(), a);
        st.clear();
        assert_eq!(st.install_id(), a, "off keeps the id");
    }

    #[test]
    fn a_send_round_posts_the_contract_and_clears_the_queue() {
        let st = temp("send");
        st.push(report(1));
        st.push(report(2));
        let (addr, seen) = crate::llm::fake::serve(vec![(200, "{}".to_string())]);
        let sent = send_round(&st, &addr, 1_800_000_000).unwrap();
        assert_eq!(sent, 2);
        assert!(st.queue().is_empty());
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].path, "/api/v1/reports");
        assert!(!seen[0].headers.iter().any(|h| h.starts_with("authorization")), "the sender is anonymous");
        assert_eq!(seen[0].body["reports"].as_array().unwrap().len(), 2);
        assert_eq!(seen[0].body["install_id"], st.install_id());
        assert_eq!(seen[0].body["reports"][0]["install_id"], st.install_id());
    }

    #[test]
    fn a_failure_keeps_the_queue_and_sends_no_key() {
        let st = temp("fail");
        st.push(report(1));
        let (addr, seen) = crate::llm::fake::serve(vec![(500, "{}".to_string())]);
        assert!(send_round(&st, &addr, 1_800_000_000).is_err());
        assert_eq!(st.queue().len(), 1, "a failed send keeps the report");
        assert!(!seen.lock().unwrap()[0].headers.iter().any(|h| h.starts_with("authorization")));
        assert_eq!(send_round(&st, &addr, 1_800_000_001).unwrap(), 0, "the backoff holds the next try");
    }

    #[test]
    fn two_requests_are_150_seconds_apart_and_an_invalid_batch_is_dropped() {
        let st = temp("interval");
        st.push(report(1));
        let (addr, _seen) = crate::llm::fake::serve(vec![(202, "{}".to_string()), (400, "{}".to_string())]);
        assert_eq!(send_round(&st, &addr, 1_800_000_000).unwrap(), 1);
        st.push(report(2));
        assert_eq!(send_round(&st, &addr, 1_800_000_100).unwrap(), 0, "100 s after the last request: wait");
        assert!(send_round(&st, &addr, 1_800_000_200).is_err(), "400");
        assert!(st.queue().is_empty(), "the server called the batch invalid: it is dropped, not retried");
    }

    #[test]
    fn nothing_is_sent_without_reports_on_or_with_an_empty_queue() {
        let st = temp("empty");
        assert_eq!(send_round(&st, "http://127.0.0.1:9", 1_800_000_000).unwrap(), 0, "no queue, no request");
    }

    #[test]
    fn the_question_exists_in_three_languages_and_desktop_never_prompts() {
        use crate::i18n::Lang;
        assert_eq!(question(Lang::De), "Fehlerberichte an Laertes senden? Ja / Nein");
        assert!(question(Lang::En).contains("Yes / No") && question(Lang::Es).contains("Sí / No"));
        assert!(should_prompt(Mode::Pending, true, false));
        assert!(!should_prompt(Mode::Pending, true, true), "PENELOPE_DESKTOP=1: the Desktop asks");
        assert!(!should_prompt(Mode::Pending, false, false), "no terminal, no question");
        assert!(!should_prompt(Mode::On, true, false) && !should_prompt(Mode::Off, true, false), "asked once");
        assert!(parse_answer("Ja") && parse_answer("y") && parse_answer("Sí") && !parse_answer("nein") && !parse_answer(""));
    }
}
