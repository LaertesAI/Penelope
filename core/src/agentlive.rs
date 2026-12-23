//! The live journal of one agent run: what a subagent does while it runs, readable by the desktop at any time.
//!
//! One file per run: `<ctx.root>/agents/live/<run_id>.jsonl`, `run_id` = `<agent>-<unix ms>`. Every line is one JSON
//! object with `t` (unix ms) and `type`: `start`, `step`, `text`, `usage` or `done` (see CONTRACT-2312.md). Writes go
//! through one lock; a line is masked by the privacy filter, every string is at most 4000 characters, and at most 40
//! journals are kept per project. A write that fails is dropped: the journal never stops a run.
//!
//! `read` returns the state of a run from its file. A run without a `done` line whose process is gone is `interrupted`.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The most characters of one string in a journal line, and the most characters of one whole line.
pub const MAX_ENTRY_CHARS: usize = 4000;
/// Journals kept per project; the oldest finished ones go first.
pub const MAX_JOURNALS: usize = 40;

static WRITE_LOCK: Mutex<()> = Mutex::new(());

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The folder of the journals of one project.
pub fn dir(ctx: &Ctx) -> PathBuf {
    ctx.root.join("agents").join("live")
}

/// A name the desktop may pass in: lower case letters, digits, `-` and `_` only. Anything else cannot name a file.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 96 && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// A new run id `<agent>-<unix ms>` that no journal of this project has yet.
pub fn new_run_id(ctx: &Ctx, agent: &str) -> String {
    let folder = dir(ctx);
    let mut ms = now_ms();
    loop {
        let id = format!("{}-{}", agent, ms);
        if !folder.join(format!("{}.jsonl", id)).exists() {
            return id;
        }
        ms += 1;
    }
}

/// The provider name of a model setting as the journal shows it.
pub fn provider_of(model: &Value) -> String {
    match model["kind"].as_str().unwrap_or("claude-cli") {
        "claude-cli" => "claude-cli".to_string(),
        "anthropic" => "anthropic".to_string(),
        kind => crate::providers::of(model).map(|p| p.name.to_string()).unwrap_or_else(|| kind.to_string()),
    }
}

/// Writes one journal. Cloning is cheap: a clone writes to the same file.
#[derive(Clone, Debug)]
pub struct Journal {
    path: PathBuf,
    run_id: String,
}

impl Journal {
    /// Starts the journal of a run and writes its `start` line. None when the folder cannot be used; the run goes on
    /// without a journal. `fields` holds agent, role, model, provider, goal and folder.
    pub fn start(ctx: &Ctx, agent: &str, run_id: Option<String>, fields: Value) -> Option<Journal> {
        let folder = dir(ctx);
        fs::create_dir_all(&folder).ok()?;
        prune(&folder);
        let run_id = run_id.filter(|id| valid_name(id)).unwrap_or_else(|| new_run_id(ctx, agent));
        let journal = Journal { path: folder.join(format!("{}.jsonl", run_id)), run_id: run_id.clone() };
        let mut line = json!({"type": "start", "run_id": run_id, "agent": agent, "pid": std::process::id()});
        if let (Value::Object(extra), Value::Object(base)) = (&fields, &mut line) {
            for (k, v) in extra {
                base.insert(k.clone(), v.clone());
            }
        }
        journal.write(line);
        Some(journal)
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Appends one line. Errors are dropped on purpose: a journal never stops a run.
    pub fn write(&self, line: Value) {
        let _ = self.try_write(line);
    }

    fn try_write(&self, mut line: Value) -> std::io::Result<()> {
        line["t"] = json!(now_ms());
        let text = bounded_line(line);
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        file.write_all(format!("{}\n", text).as_bytes())
    }

    /// The `done` line that ends the run.
    pub fn done(&self, state: &str, report: &str, eur: f64) {
        self.write(json!({"type": "done", "state": state, "report": report, "eur": eur}));
    }
}

/// Ends a run that stopped without its `done` line: an error before the first step, or a panic. Without this line the
/// desktop would show the agent as running for as long as Penelope lives.
pub fn close_failed(ctx: &Ctx, agent: &str, run_id: &str, goal: &str, error: &str) {
    if !valid_name(run_id) { return; }
    let path = dir(ctx).join(format!("{}.jsonl", run_id));
    let text = fs::read_to_string(&path).unwrap_or_default();
    if text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).any(|v| v["type"] == "done") { return; }
    let journal = if text.is_empty() {
        Journal::start(ctx, agent, Some(run_id.to_string()), json!({"goal": goal}))
    } else {
        Some(Journal { path, run_id: run_id.to_string() })
    };
    if let Some(j) = journal { j.done("failed", error, 0.0); }
}

/// Masks every string, cuts it to the entry limit and shortens the longest string until the line fits.
fn bounded_line(mut line: Value) -> String {
    mask_value(&mut line);
    let mut text = line.to_string();
    for _ in 0..8 {
        if text.chars().count() <= MAX_ENTRY_CHARS {
            break;
        }
        let excess = text.chars().count() - MAX_ENTRY_CHARS;
        let Some(longest) = longest_string_key(&line) else { break };
        let value = line[&longest].as_str().unwrap_or("").to_string();
        let keep = value.chars().count().saturating_sub(excess + 16);
        line[&longest] = json!(value.chars().take(keep).collect::<String>());
        text = line.to_string();
    }
    text
}

fn mask_value(v: &mut Value) {
    match v {
        Value::String(s) => {
            let cut: String = s.chars().take(MAX_ENTRY_CHARS).collect();
            *s = crate::privacy::mask(&cut).0;
        }
        Value::Array(items) => items.iter_mut().for_each(mask_value),
        Value::Object(map) => map.values_mut().for_each(mask_value),
        _ => {}
    }
}

fn longest_string_key(line: &Value) -> Option<String> {
    line.as_object()?
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.chars().count())))
        .filter(|(_, n)| *n > 0)
        .max_by_key(|(_, n)| *n)
        .map(|(k, _)| k)
}

/// Keeps at most `MAX_JOURNALS` files: the oldest journal that has ended goes first. A running one is never removed.
fn prune(folder: &Path) {
    let Ok(entries) = fs::read_dir(folder) else { return };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("jsonl"))
        .map(|p| (fs::metadata(&p).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH), p))
        .collect();
    files.sort();
    while files.len() >= MAX_JOURNALS {
        let Some(pos) = files.iter().position(|(_, p)| !summarize(p).running) else { break };
        let (_, path) = files.remove(pos);
        let _ = fs::remove_file(path);
    }
}

/// What the file of one run says, without the steps.
struct Summary {
    running: bool,
}

fn summarize(path: &Path) -> Summary {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut done = false;
    let mut pid = 0u64;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        match v["type"].as_str() {
            Some("start") => pid = v["pid"].as_u64().unwrap_or(0),
            Some("done") => done = true,
            _ => {}
        }
    }
    let alive = pid != 0 && process_alive(pid);
    Summary { running: !done && alive }
}

#[cfg(target_os = "linux")]
pub(crate) fn process_alive(pid: u64) -> bool {
    Path::new(&format!("/proc/{}", pid)).exists()
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn process_alive(pid: u64) -> bool {
    std::process::Command::new("kill").args(["-0", &pid.to_string()]).stderr(std::process::Stdio::null())
        .status().map(|s| s.success()).unwrap_or(true)
}

#[cfg(not(unix))]
pub(crate) fn process_alive(_pid: u64) -> bool {
    true
}

/// The newest journal of an agent: `<name>-<ms>` with digits after the last dash of the agent name.
fn latest_for_agent(folder: &Path, agent: &str) -> Option<PathBuf> {
    let prefix = format!("{}-", agent);
    fs::read_dir(folder).ok()?
        .flatten()
        .map(|e| e.path())
        .filter_map(|p| {
            let stem = p.file_stem()?.to_str()?.to_string();
            let rest = stem.strip_prefix(&prefix)?;
            (!rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())).then(|| (rest.parse::<u64>().unwrap_or(0), p))
        })
        .max_by_key(|(ms, _)| *ms)
        .map(|(_, p)| p)
}

/// The state and the steps of one run. `name_or_run_id` is an agent name (then its newest run) or a run id. A name
/// outside `[a-z0-9_-]` is not looked up at all, so it never names a path.
pub fn read(ctx: &Ctx, name_or_run_id: &str) -> Value {
    let key = name_or_run_id.trim();
    let not_found = json!({"found": false});
    if !valid_name(key) {
        return not_found;
    }
    let folder = dir(ctx);
    let direct = folder.join(format!("{}.jsonl", key));
    let Some(path) = (if direct.is_file() { Some(direct) } else { latest_for_agent(&folder, key) }) else {
        return not_found;
    };
    let Ok(text) = fs::read_to_string(&path) else { return not_found };

    let mut out = json!({
        "found": true, "run_id": "", "agent": "", "role": "", "model": "", "provider": "", "goal": "", "folder": "",
        "state": "running", "started_at": 0, "ended_at": 0, "tokens_in": 0, "tokens_out": 0, "eur": 0.0, "report": "",
        "steps": []
    });
    let mut steps: Vec<Value> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let (mut tokens_in, mut tokens_out) = (0u64, 0u64);
    let mut pid = 0u64;
    let mut done_state: Option<String> = None;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let t = v["t"].as_u64().unwrap_or(0);
        match v["type"].as_str().unwrap_or("") {
            "start" => {
                pid = v["pid"].as_u64().unwrap_or(0);
                out["started_at"] = json!(t);
                for k in ["run_id", "agent", "role", "model", "provider", "goal", "folder"] {
                    out[k] = json!(v[k].as_str().unwrap_or(""));
                }
            }
            "step" => {
                let id = v["id"].as_str().unwrap_or("").to_string();
                let entry = json!({
                    "id": id, "step": v["step"].as_str().unwrap_or(""), "role": v["role"].as_str().unwrap_or(""),
                    "model": v["model"].as_str().unwrap_or(""), "tool": v["tool"].as_str().unwrap_or(""),
                    "detail": v["detail"].as_str().unwrap_or(""), "state": v["state"].as_str().unwrap_or("running"),
                    "ms": v["ms"].as_u64().unwrap_or(0), "summary": v["summary"].as_str().unwrap_or("")
                });
                match index.get(&id) {
                    Some(&i) => steps[i] = entry,
                    None => {
                        index.insert(id, steps.len());
                        steps.push(entry);
                    }
                }
            }
            "text" => steps.push(json!({"text": v["text"].as_str().unwrap_or("")})),
            "usage" => {
                tokens_in += v["in"].as_u64().unwrap_or(0);
                tokens_out += v["out"].as_u64().unwrap_or(0);
            }
            "done" => {
                out["ended_at"] = json!(t);
                out["eur"] = json!(v["eur"].as_f64().unwrap_or(0.0));
                out["report"] = json!(v["report"].as_str().unwrap_or(""));
                done_state = Some(v["state"].as_str().unwrap_or("done").to_string());
            }
            _ => {}
        }
    }
    out["state"] = json!(match done_state {
        Some(s) => s,
        None if pid != 0 && process_alive(pid) => "running".to_string(),
        None => "interrupted".to_string(),
    });
    out["tokens_in"] = json!(tokens_in);
    out["tokens_out"] = json!(tokens_out);
    out["steps"] = json!(steps);
    if out["run_id"].as_str().unwrap_or("").is_empty() {
        out["run_id"] = json!(path.file_stem().and_then(|s| s.to_str()).unwrap_or(""));
    }
    out
}

/// Turns the events of one step (tool calls and text) into journal lines, with the duration of each tool call.
/// Without a journal every call does nothing.
pub struct StepSink {
    journal: Option<Journal>,
    step: String,
    role: String,
    model: String,
    provider: String,
    started: Instant,
    pending: HashMap<String, (Instant, String)>,
    text: String,
}

impl StepSink {
    pub fn new(journal: Option<Journal>, step: &str, role: &str, model: &Value) -> StepSink {
        StepSink {
            journal,
            step: step.to_string(),
            role: role.to_string(),
            model: model["model"].as_str().unwrap_or("").to_string(),
            provider: provider_of(model),
            started: Instant::now(),
            pending: HashMap::new(),
            text: String::new(),
        }
    }

    /// A sink that writes nothing, for a task without a journal.
    pub fn off() -> StepSink {
        StepSink::new(None, "", "", &json!({}))
    }

    /// The model of the next lines, after a step climbed to a larger one.
    pub fn set_model(&mut self, model: &Value) {
        self.model = model["model"].as_str().unwrap_or("").to_string();
        self.provider = provider_of(model);
    }

    fn line(&self, v: Value) {
        if let Some(j) = &self.journal {
            j.write(v);
        }
    }

    /// The `step` line of the whole step, `running` at the start and `done` or `failed` at the end.
    pub fn step_state(&self, state: &str, summary: &str) {
        self.line(json!({"type": "step", "id": self.step, "step": self.step, "role": self.role, "model": self.model,
            "tool": "", "detail": "", "state": state, "ms": self.started.elapsed().as_millis() as u64, "summary": summary}));
    }

    pub fn tool_start(&mut self, id: &str, name: &str, detail: &str) {
        self.pending.insert(id.to_string(), (Instant::now(), name.to_string()));
        self.line(json!({"type": "step", "id": id, "step": self.step, "role": self.role, "model": self.model,
            "tool": name, "detail": detail, "state": "running", "ms": 0, "summary": ""}));
    }

    pub fn tool_end(&mut self, id: &str, ok: bool, summary: &str) {
        let (since, name) = self.pending.remove(id).unwrap_or_else(|| (self.started, String::new()));
        let short: String = summary.chars().take(240).collect();
        self.line(json!({"type": "step", "id": id, "step": self.step, "role": self.role, "model": self.model,
            "tool": name, "detail": "", "state": if ok { "done" } else { "failed" },
            "ms": since.elapsed().as_millis() as u64, "summary": short}));
    }

    /// Text the model wrote. Pieces are collected and written as one `text` line when the step ends.
    pub fn text_piece(&mut self, piece: &str) {
        if self.text.chars().count() < MAX_ENTRY_CHARS {
            self.text.push_str(piece);
        }
    }

    /// Writes the collected text and the usage of the step.
    pub fn usage(&mut self, tokens_in: u64, tokens_out: u64) {
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() {
            self.line(json!({"type": "text", "step": self.step, "text": text}));
        }
        self.line(json!({"type": "usage", "in": tokens_in, "out": tokens_out}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh(tag: &str) -> (PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("penelope-live-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        (dir, ctx)
    }

    #[test]
    fn a_journal_holds_start_steps_and_done_and_read_shows_them() {
        let (dir, ctx) = fresh("basic");
        let model = json!({"kind": "openai", "base_url": "http://127.0.0.1:9/v1", "model": "m-1"});
        let j = Journal::start(&ctx, "scout7", None, json!({"role": "worker", "model": "m-1", "provider": "openai",
            "goal": "look at the log", "folder": "/tmp/x"})).unwrap();
        let mut sink = StepSink::new(Some(j.clone()), "work", "worker", &model);
        sink.step_state("running", "");
        sink.tool_start("c1", "read", "README.md");
        sink.tool_end("c1", true, "12 lines");
        sink.text_piece("Found it.");
        sink.usage(120, 15);
        sink.step_state("done", "Found it.");
        j.done("done", "all good", 0.0021);
        let v = read(&ctx, "scout7");
        assert_eq!(v["found"], json!(true));
        assert_eq!(v["state"], json!("done"));
        assert_eq!(v["model"], json!("m-1"));
        assert_eq!(v["role"], json!("worker"));
        assert_eq!(v["tokens_in"], json!(120));
        assert_eq!(v["report"], json!("all good"));
        let steps = v["steps"].as_array().unwrap();
        assert!(steps.iter().any(|s| s["tool"] == json!("read") && s["state"] == json!("done")));
        assert!(steps.iter().any(|s| s["id"] == json!("work") && s["state"] == json!("done")));
        assert!(steps.iter().any(|s| s["text"] == json!("Found it.")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_without_done_whose_process_is_gone_is_interrupted() {
        let (dir, ctx) = fresh("interrupted");
        fs::create_dir_all(dir_of(&ctx)).unwrap();
        fs::write(dir_of(&ctx).join("gone-1.jsonl"), format!("{}\n", json!({"t": 1, "type": "start", "run_id": "gone-1",
            "agent": "gone", "pid": 4_194_303u64}))).unwrap();
        assert_eq!(read(&ctx, "gone-1")["state"], json!("interrupted"));
        assert_eq!(read(&ctx, "gone")["run_id"], json!("gone-1"));
        let _ = fs::remove_dir_all(&dir);
    }

    fn dir_of(ctx: &Ctx) -> PathBuf {
        dir(ctx)
    }

    #[test]
    fn names_outside_the_allowed_set_never_name_a_file() {
        let (dir, ctx) = fresh("names");
        assert_eq!(read(&ctx, "../../etc/passwd")["found"], json!(false));
        assert_eq!(read(&ctx, "A.B")["found"], json!(false));
        assert_eq!(read(&ctx, "")["found"], json!(false));
        assert_eq!(read(&ctx, "nobody")["found"], json!(false));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn entries_are_masked_and_capped_at_the_entry_limit() {
        let (dir, ctx) = fresh("caps");
        let j = Journal::start(&ctx, "capped", None, json!({"goal": "g"})).unwrap();
        let long = "x".repeat(10_000);
        j.write(json!({"type": "text", "step": "s", "text": format!("api_key=sk-test-1234567890abcdef {}", long)}));
        let raw = fs::read_to_string(&j.path).unwrap();
        let last = raw.lines().last().unwrap();
        assert!(last.chars().count() <= MAX_ENTRY_CHARS, "{} chars", last.chars().count());
        assert!(!raw.contains("sk-test-1234567890abcdef"), "the key must be masked");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn at_most_forty_journals_are_kept() {
        let (dir, ctx) = fresh("count");
        for i in 0..45 {
            let j = Journal::start(&ctx, "many", Some(format!("many-{}", 1_000 + i)), json!({"goal": "g"})).unwrap();
            j.done("done", "", 0.0);
        }
        let n = fs::read_dir(dir_of(&ctx)).unwrap().flatten().filter(|e| e.path().extension().map(|x| x == "jsonl").unwrap_or(false)).count();
        assert!(n <= MAX_JOURNALS, "{} journals", n);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failing_folder_does_not_stop_the_run() {
        let (dir, ctx) = fresh("broken");
        fs::create_dir_all(&ctx.root).unwrap();
        fs::write(ctx.root.join("agents"), "a file where the folder goes").unwrap();
        assert!(Journal::start(&ctx, "nope", None, json!({})).is_none());
        let sink = StepSink::off();
        sink.step_state("running", "");
        let _ = fs::remove_dir_all(&dir);
    }
}
