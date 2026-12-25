//! The link to the web page, shared by the window and by the instance of a persistent Blob.
//!
//! The window sends its own heartbeat and uses the rows and the two calls below. While the window is closed, one instance
//! of a persistent Blob sends the heartbeat instead (`bridge`), so the page still sees the Blobs, stops them, writes to
//! them and answers their questions. Nothing that leaves this PC skips `masked`, and no command from the page is trusted.

pub mod asks;
pub mod blobs;

use crate::blobservice::{self, Target};
use crate::config::Ctx;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

/// The usual step between two heartbeats.
pub const BEAT_SECONDS: u64 = 15;
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteCommandItem {
    pub id: i64,
    pub target_kind: String,
    pub target_name: String,
    pub action: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HeartbeatResponse {
    pub online: bool,
    pub commands: Vec<RemoteCommandItem>,
    /// Seconds until the server wants the next heartbeat.
    pub next_seconds: u64,
}

/// The site must be `default_site` or the server in `LAERTES_SELF_HOSTED_SITE`; loopback only with `allow_dev`.
pub fn safe_site(site: &str, default_site: &str, allow_dev: bool) -> Result<String, String> {
    let text = site.trim();
    if text.is_empty() {
        return Err("no Laertes address is set".to_string());
    }
    if text.chars().any(char::is_whitespace) {
        return Err("the Laertes address must not contain whitespace".to_string());
    }
    let url = url::Url::parse(text).map_err(|_| "the Laertes address is not a valid URL".to_string())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("the Laertes address must not carry a user name or password".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("the Laertes address must not carry a query or fragment".to_string());
    }
    let scheme = url.scheme().to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err("the Laertes address must start with https://".to_string());
    }
    let raw_host = url.host_str().ok_or_else(|| "the Laertes address has no host".to_string())?;
    let host = raw_host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    if matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1") {
        if !allow_dev {
            return Err("loopback Laertes addresses are disabled outside tests unless LAERTES_ALLOW_DEV_SITE=1".to_string());
        }
        return Ok(url.as_str().trim_end_matches('/').to_string());
    }
    if !crate::cloud::is_self_hosted_with(url.as_str(), Some(default_site)) && !crate::cloud::is_self_hosted(url.as_str()) {
        return Err(format!("only {default_site} or the server in LAERTES_SELF_HOSTED_SITE is allowed"));
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// The value with every secret masked in every text. All that leaves this PC for the web page goes through here, so a new
/// field cannot forget it. Names of Blobs and teams and ids stay: the page sends them back as they are.
fn masked(value: &Value) -> Value {
    match value {
        Value::String(text) => json!(crate::privacy::mask(text).0),
        Value::Array(items) => Value::Array(items.iter().map(masked).collect()),
        Value::Object(map) => Value::Object(
            map.iter().map(|(k, v)| (k.clone(), if matches!(k.as_str(), "id" | "name" | "machine_id") { v.clone() } else { masked(v) })).collect(),
        ),
        other => other.clone(),
    }
}

fn post(base: &str, path: &str, token: &str, body: &Value) -> Result<Value, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("missing Laertes desktop token".to_string());
    }
    let answer = ureq::post(&format!("{}{}", base, path)).timeout(TIMEOUT).set("Authorization", &format!("Bearer {}", token)).send_json(masked(body));
    let (status, value) = match answer {
        Ok(r) => (r.status(), r.into_json::<Value>().unwrap_or_else(|_| json!({}))),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json::<Value>().unwrap_or_else(|_| json!({}))),
        Err(e) => return Err(format!("the Laertes server cannot be reached: {}", e)),
    };
    if status != 200 {
        let detail = value["detail"].as_str().or_else(|| value["error"].as_str()).unwrap_or("");
        return Err(format!("the Laertes server answered {} {}", status, detail).trim_end().to_string());
    }
    Ok(value)
}

/// Sends the state of this PC and claims the queued commands. `base` comes from `safe_site`.
pub fn heartbeat(base: &str, token: &str, payload: &Value) -> Result<HeartbeatResponse, String> {
    let value = post(base, "/api/v1/cloud/pc/heartbeat", token, payload)?;
    let commands = value["commands"].as_array().map(|arr| {
        arr.iter().filter_map(|c| {
            let text = |k: &str| c[k].as_str().unwrap_or("").to_string();
            Some(RemoteCommandItem { id: c["id"].as_i64().filter(|n| *n > 0)?, target_kind: text("target_kind"), target_name: text("target_name"), action: text("action"), text: text("text") })
        }).collect()
    }).unwrap_or_default();
    Ok(HeartbeatResponse {
        online: value["online"].as_bool().unwrap_or(true),
        commands,
        // Never shorter than 3 seconds and never so long that this PC counts as offline.
        next_seconds: value["next_seconds"].as_u64().unwrap_or(BEAT_SECONDS).clamp(3, 30),
    })
}

/// The result of a claimed command.
pub fn reply(base: &str, token: &str, command_id: i64, ok: bool, text: &str, error: &str) -> Result<(), String> {
    post(base, "/api/v1/cloud/pc/reply", token, &json!({"command_id": command_id, "ok": ok, "reply": text, "error": error})).map(|_| ())
}

pub fn host_name() -> String {
    std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).ok().filter(|s| !s.trim().is_empty())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "desktop".to_string())
}

/// One row per Blob for the page, with its open questions.
pub fn blob_rows(ctx: &Ctx, approvals: Option<&Path>, may_approve: bool) -> Vec<Value> {
    let raw = crate::agents::rows_json(ctx);
    raw["active"].as_array().map(|arr| {
        arr.iter().map(|a| {
            let busy = a["busy"].as_bool().unwrap_or(false);
            let act = a["activity"]["activity"].as_str().unwrap_or(if busy { "working" } else { "idle" });
            let name = a["name"].as_str().unwrap_or("");
            let (last_text, last_at) = blobs::last_line(ctx, name);
            let step = if busy && act != "waiting_for_human" { a["activity"]["detail"].as_str().unwrap_or("") } else { "" };
            let mut row = json!({
                "name": name,
                "role": a["role"].as_str().unwrap_or("worker"),
                "status": act,
                "folder": a["workspace_dir"].as_str().unwrap_or(""),
                "route_mode": a["route_mode"].as_str().unwrap_or("triangle"),
                "model": a["model"].as_str().unwrap_or(""),
                "online": true,
                "last_text": last_text,
                "last_at": last_at,
                "step": blobs::short(step, 120),
                "steps": blobs::last_steps(ctx, name),
                "files": blobs::changed_files(ctx, name),
                "asks": asks::list(ctx, approvals, name, may_approve),
            });
            if let Some(eur) = crate::agentchat::total_spend(ctx, name) {
                row["cost_eur"] = json!(eur);
            }
            row
        }).collect()
    }).unwrap_or_default()
}

/// The last lines of a team chat: who wrote, when, and the text. The page draws "Du" on the right.
pub fn chat_messages(ctx: &Ctx, team: &str) -> Vec<Value> {
    let view = crate::teams::chat_view(&crate::teams::read_lines(ctx, team));
    view[view.len().saturating_sub(30)..].iter()
        .map(|l| json!({"at": crate::reports::iso(l.t), "from": if l.of_person() { "Du" } else { l.from.as_str() }, "text": l.text}))
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------------
// The bridge of an instance, while the window is closed
// ---------------------------------------------------------------------------------------------------------------------

/// Where the program of the window keeps its own token; without it the token of the terminal is used.
static TOKEN: OnceLock<fn() -> Option<String>> = OnceLock::new();

pub fn set_token_source(f: fn() -> Option<String>) {
    let _ = TOKEN.set(f);
}

fn epoch() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn alive_file() -> PathBuf {
    crate::autoroute::state_dir().join("app.alive")
}

/// The window says that it runs: then it serves the page and the instances stay quiet.
pub fn mark_app_alive() {
    let _ = std::fs::create_dir_all(crate::autoroute::state_dir());
    let _ = std::fs::write(alive_file(), format!("{}:{}", std::process::id(), epoch()));
}

pub fn app_alive() -> bool {
    crate::agentchat::lock_alive(&alive_file())
}

fn snapshot(ctx: &Ctx) -> Value {
    let mut rows = blob_rows(ctx, Some(&blobservice::asks_dir()), asks::approve_from_web());
    for row in &mut rows {
        let t = Target::Blob(row["name"].as_str().unwrap_or("").to_string());
        row["online"] = json!(blobservice::running(ctx, &t));
    }
    let teams: Vec<Value> = crate::teams::list_json(ctx)["teams"].as_array().into_iter().flatten().filter_map(|t| t["name"].as_str())
        .map(|n| json!({"name": n, "members": crate::teams::members(ctx, n), "messages": chat_messages(ctx, n)}))
        .collect();
    json!({
        "machine_id": "default",
        "hostname": host_name(),
        "app_version": env!("CARGO_PKG_VERSION"),
        "cwd": ctx.root.parent().unwrap_or(&ctx.root).display().to_string(),
        "blobs": rows,
        "teams": teams,
        "workflows": [],
        // Adding and removing Blobs needs the open window.
        "features": ["answer_asks"],
        "delegations": blobs::delegations(ctx),
    })
}

/// One command of the page, handled while the window is closed. Only persistent Blobs and teams work then.
pub fn execute(ctx: &Ctx, cmd: &RemoteCommandItem) -> Result<String, String> {
    let name = cmd.target_name.trim().trim_start_matches('$').to_lowercase();
    let target = match cmd.target_kind.as_str() {
        "blob" => Target::Blob(name.clone()),
        "team" => Target::Team(name.clone()),
        _ => return Err("Das geht nur, wenn Penelope offen ist.".to_string()),
    };
    let persist = blobservice::persist_of(ctx, &target);
    if !persist.on {
        return Err("Penelope ist geschlossen: Jetzt antworten nur dauerhafte Blobs und Teams.".to_string());
    }
    // Stop cancels the running work; with nothing running it pauses the tasks until the next message.
    if cmd.action == "stop" {
        let busy = match &target {
            Target::Blob(n) => crate::agentchat::is_busy(ctx, n),
            Target::Team(_) => false,
        };
        if busy && blobservice::stop_instance(ctx, &target) {
            return Ok("Lauf gestoppt.".to_string());
        }
        blobservice::set_paused(ctx, &target, true)?;
        blobservice::stop_instance(ctx, &target);
        return Ok("Angehalten. Die nächste Nachricht startet ihn wieder.".to_string());
    }
    if let Err(refusal) = crate::release::require() {
        return Err(refusal.text(crate::i18n::of(&ctx.cfg)));
    }
    if blobs::is_manage(&cmd.action) {
        return Err("Das geht nur, wenn Penelope offen ist.".to_string());
    }
    let mut text = cmd.text.clone();
    if cmd.action == "answer" {
        let reply = asks::parse(&text)?;
        if !asks::is_resume(ctx, &name, &reply)? {
            return asks::answer(ctx, &blobservice::asks_dir(), &name, &reply, asks::approve_from_web());
        }
        crate::agentchat::resume_after_human(ctx, &name)?;
        text = crate::agentchat::RESUME_TEXT.to_string();
    }
    if persist.paused {
        blobservice::set_paused(ctx, &target, false)?;
    }
    match target {
        Target::Team(team) => {
            let from = crate::teams::session_label(ctx);
            crate::teams::post_person(ctx, &team, &from, "*", "ask", &text)?;
            Ok(String::new())
        }
        // Every instance, this one too, takes the message through its inbox: one turn at a time.
        Target::Blob(_) if blobservice::running(ctx, &target) => blobservice::forward(ctx, &name, &text, None),
        Target::Blob(_) => Err(format!("Die Instanz von {} läuft gerade nicht.", name)),
    }
}

/// The heartbeat loop of an instance. Silent while the window is open, the server is off, no account is connected or
/// another instance already does it.
pub(crate) fn bridge(ctx: Ctx, stop: std::sync::Arc<AtomicBool>) {
    let mut wait = 1;
    let mut lock = None;
    let mut said = String::new();
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(250));
        if wait > 0 {
            wait -= 1;
            continue;
        }
        wait = BEAT_SECONDS * 4;
        let user = crate::cloud::user_config().unwrap_or(Value::Null);
        let token = || TOKEN.get().and_then(|f| f()).or_else(crate::cloud::customer_token);
        if app_alive() || !crate::cloud::server_enabled() || user["onboarding"]["account"] != "connected" {
            lock = None;
            continue;
        }
        if lock.is_none() {
            lock = crate::agentchat::claim_file(&crate::autoroute::state_dir(), "bridge.lock").ok().flatten();
        }
        if lock.is_none() {
            continue;
        }
        let _ = std::fs::write(crate::autoroute::state_dir().join("bridge.lock"), format!("{}:{}", std::process::id(), epoch()));
        let allow_dev = std::env::var("LAERTES_ALLOW_DEV_SITE").is_ok_and(|v| v.trim() == "1");
        let beat = safe_site(user["onboarding"]["site"].as_str().unwrap_or(""), crate::cloud::DEFAULT_URL, allow_dev).and_then(|base| {
            let token = token().ok_or("no desktop token")?;
            let answer = heartbeat(&base, &token, &snapshot(&ctx))?;
            for cmd in answer.commands {
                let (ctx, base, token) = (ctx.clone(), base.clone(), token.clone());
                std::thread::spawn(move || {
                    let done = execute(&ctx, &cmd);
                    let (ok, text, error) = match done {
                        Ok(t) => (true, t, String::new()),
                        Err(e) => (false, String::new(), e),
                    };
                    if let Err(e) = reply(&base, &token, cmd.id, ok, &text, &error) {
                        eprintln!("penelope: phone bridge reply {} failed: {}", cmd.id, e);
                    }
                });
            }
            Ok(answer.next_seconds)
        });
        let now = match beat {
            Ok(next) => {
                wait = next * 4;
                "online".to_string()
            }
            Err(e) => e,
        };
        if now != said {
            eprintln!("penelope: phone bridge {}", now);
            said = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentchat::tests::{project, store};

    #[test]
    fn what_goes_to_the_web_page_carries_no_secret() {
        let key = format!("sk-ant-{}", "api03-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789");
        let (address, seen) = crate::llm::fake::serve(vec![(200, json!({"commands": [{"id": 3, "target_kind": "blob", "target_name": "ann", "action": "stop"}], "next_seconds": 1}).to_string())]);
        let base = safe_site(&address, "https://example.test", true).unwrap();
        let answer = heartbeat(&base, "tok", &json!({"blobs": [{"name": "kai", "last_text": format!("API_KEY={}", key)}]})).unwrap();
        assert_eq!((answer.next_seconds, answer.commands[0].id, answer.commands[0].action.as_str()), (3, 3, "stop"));
        let sent = seen.lock().unwrap()[0].body.to_string();
        assert!(!sent.contains(&key) && sent.contains("\"kai\""), "{}", sent);
    }

    #[test]
    fn with_the_window_closed_only_persistent_blobs_take_orders() {
        let (ctx, _) = project("bridge", vec![]);
        store(&ctx, &["ann"]);
        let cmd = |action: &str| RemoteCommandItem { id: 1, target_kind: "blob".into(), target_name: "ann".into(), action: action.into(), text: "hi".into() };
        assert!(execute(&ctx, &cmd("message")).unwrap_err().contains("nur dauerhafte"));
        crate::agents::patch_entry(&ctx, "ann", |e| e["persist"] = json!({"on": true, "daily_eur": 1.0})).unwrap();
        assert!(execute(&ctx, &cmd("stop")).unwrap().contains("Angehalten"));
        assert!(blobservice::persist_of(&ctx, &Target::Blob("ann".into())).paused);
        assert!(execute(&ctx, &cmd("create_blob")).is_err());
        let workflow = RemoteCommandItem { target_kind: "workflow".into(), ..cmd("start") };
        assert!(execute(&ctx, &workflow).is_err());
    }
}
