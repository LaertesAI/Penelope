//! Workflows: a small script that drives several agents deterministically.
//!
//! The script runs in Rhai with no file, network or process access. Every agent runs with the normal
//! Penelope tools, Eurykleia, the gates and the route. The journal keeps every call, so a crash does
//! not repeat a finished call. The script can ask the user before and during the run.

use crate::config::Ctx;
use regex::Regex;
use rhai::{Array, Dynamic, Engine, EvalAltResult, FnPtr, ImmutableString, Map, NativeCallContext, Position, Scope};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// What the caller allows the workflow to do.
pub struct RunOptions {
    pub args: Value,
    pub budget_eur: f64,
    pub budget_tokens: u64,
    pub max_parallel: usize,
    pub confirm: bool,
    pub cancel: Arc<AtomicBool>,
    pub ask: Option<Box<dyn FnMut(&[Value]) -> Result<Vec<Value>, String>>>,
    /// Continue the run with this id and take finished calls from its journal.
    pub resume_id: Option<String>,
    /// Optional structured live event callback matching Desktop's `penelope://workflow` payload schema.
    pub on_event: Option<Arc<dyn Fn(Value) + Send + Sync>>,
}

impl std::fmt::Debug for RunOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunOptions")
            .field("args", &self.args)
            .field("budget_eur", &self.budget_eur)
            .field("budget_tokens", &self.budget_tokens)
            .field("max_parallel", &self.max_parallel)
            .field("confirm", &self.confirm)
            .field("cancel", &self.cancel)
            .field("ask", &self.ask.as_ref().map(|_| "<fn>"))
            .field("resume_id", &self.resume_id)
            .field("on_event", &self.on_event.as_ref().map(|_| "<cb>"))
            .finish()
    }
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            args: json!({}),
            budget_eur: 0.0,
            budget_tokens: 0,
            max_parallel: default_max_parallel(),
            confirm: true,
            cancel: Arc::new(AtomicBool::new(false)),
            ask: None,
            resume_id: None,
            on_event: None,
        }
    }
}

/// The default number of parallel agents from the machine, not from a wish: the slots of `governor.rs`, at most 6, and
/// at most one agent per 1.5 GB of available memory. On the owner's machine the memory bound is the one that matters.
pub fn default_max_parallel() -> usize {
    let by_cpu = crate::governor::limits_for(&crate::governor::machine()).agents.min(6);
    let free_gb = fs::read_to_string("/proc/meminfo").ok()
        .and_then(|text| text.lines().find(|l| l.starts_with("MemAvailable:"))
            .and_then(|l| l.split_whitespace().nth(1)).and_then(|k| k.parse::<u64>().ok()))
        .map(|kib| kib as f64 / 1024.0 / 1024.0);
    match free_gb {
        Some(gb) => by_cpu.min((gb / 1.5).floor().max(1.0) as usize),
        None => by_cpu,
    }
}

/// What a run produced.
#[derive(Debug)]
pub struct RunResult {
    pub id: String,
    pub output: Value,
    pub eur: f64,
    pub tokens: u64,
    pub journal: PathBuf,
}

#[derive(Clone)]
struct EventSink {
    id: String,
    name: String,
    started: u64,
    budget_eur: f64,
    budget_tokens: u64,
    planned_agents: usize,
    /// The folder of the run. Agents that work right now have one file each in `running/`.
    dir: PathBuf,
    cb: Option<Arc<dyn Fn(Value) + Send + Sync>>,
}

impl EventSink {
    fn emit(
        &self,
        event: &str,
        state_str: &str,
        finished: Option<u64>,
        eur: f64,
        tokens: u64,
        agents_done: usize,
        phase: &str,
        phases: &[String],
        extra: Value,
    ) {
        mark_running(&self.dir, event, &extra);
        let Some(cb) = &self.cb else { return };
        let phase_rows: Vec<Value> = phases
            .iter()
            .map(|p| {
                json!({
                    "title": p,
                    "state": if state_str == "running" && p == phase { "running" } else { "done" }
                })
            })
            .collect();
        let mut payload = json!({
            "id": self.id,
            "event": event,
            "name": self.name,
            "phase": phase,
            "eur": eur,
            "tokens": tokens,
            "status": {
                "id": self.id,
                "name": self.name,
                "state": state_str,
                "can_stop": state_str == "running",
                "can_resume": matches!(state_str, "failed" | "stopped" | "interrupted"),
                "started": self.started,
                "finished": finished,
                "budget_eur": self.budget_eur,
                "budget_tokens": self.budget_tokens,
                "eur": eur,
                "tokens": tokens,
                "agents_done": agents_done,
                "agents_total": self.planned_agents.max(agents_done),
                "resumes": 0,
                "phases": phase_rows,
                "active": if state_str == "running" { json!({"phase": phase}) } else { Value::Null },
                "error": extra["error"].as_str().unwrap_or(""),
                "output": extra["output"].as_str().unwrap_or(""),
            }
        });
        if let (Some(dst), Some(src)) = (payload.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        cb(payload);
    }
}

/// Writes `running/KEY.json` while an agent of a run works, so an interface that reads the run folder can list it.
fn mark_running(dir: &Path, event: &str, extra: &Value) {
    let key: String = extra["key"].as_str().unwrap_or("").chars().filter(char::is_ascii_alphanumeric).take(64).collect();
    if key.is_empty() || dir.as_os_str().is_empty() {
        return;
    }
    let path = dir.join("running").join(format!("{}.json", key));
    match event {
        "step_start" => {
            let _ = fs::create_dir_all(dir.join("running"));
            let (prompt, _) = crate::privacy::mask(extra["prompt"].as_str().unwrap_or(""));
            let row = json!({"key": key, "label": extra["label"], "phase": extra["phase"], "prompt": prompt});
            let _ = fs::write(path, row.to_string());
        }
        "step_complete" | "step_failed" => {
            let _ = fs::remove_file(path);
        }
        _ => {}
    }
}

/// The agents a run works on right now: `{key, label, phase, prompt}`. The caller asks only for a run that is alive.
pub fn running_agents(dir: &Path) -> Vec<Value> {
    let mut rows: Vec<(std::time::SystemTime, Value)> = fs::read_dir(dir.join("running")).into_iter().flatten().flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, serde_json::from_str(&fs::read_to_string(e.path()).ok()?).ok()?)))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1["key"].as_str().cmp(&b.1["key"].as_str())));
    rows.into_iter().map(|(_, v)| v).collect()
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

struct State {
    ctx: Ctx,
    id: String,
    dir: PathBuf,
    spent_eur: f64,
    spent_tokens: u64,
    budget_eur: f64,
    budget_tokens: u64,
    /// `<run dir>/spent.jsonl`: one meter line per booked model call of this run, keyed by the step.
    meter_file: PathBuf,
    max_parallel: usize,
    depth: usize,
    /// The loop round of `loop_until`. It is part of the journal key, so round 2 is a new call, not the memoized
    /// answer of round 1.
    loop_round: u32,
    cancel: Arc<AtomicBool>,
    resume: HashMap<String, Value>,
    ask: Option<Box<dyn FnMut(&[Value]) -> Result<Vec<Value>, String>>>,
    agents_done: Arc<std::sync::atomic::AtomicUsize>,
    current_phase: String,
    phases: Vec<String>,
    events: EventSink,
}

impl State {
    fn record_phase(&mut self, phase: &str) {
        let p = phase.trim();
        if !p.is_empty() && !matches!(p, "parallel" | "pipeline" | "loop" | "ask") {
            self.current_phase = p.to_string();
            if !self.phases.iter().any(|x| x == p) {
                self.phases.push(p.to_string());
            }
        }
    }

    fn emit(&self, event: &str, extra: Value) {
        let done = self.agents_done.load(Ordering::SeqCst);
        self.events.emit(
            event,
            "running",
            None,
            self.spent_eur,
            self.spent_tokens,
            done,
            &self.current_phase,
            &self.phases,
            extra,
        );
    }
}

fn fail(msg: impl Into<String>) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(msg.into().into(), Position::NONE))
}

fn dynamic(v: Value) -> Result<Dynamic, Box<EvalAltResult>> {
    rhai::serde::to_dynamic(v.clone()).map_err(|e| fail(format!("cannot hand {} to the script: {}", v, e)))
}

fn value(v: &Dynamic) -> Result<Value, Box<EvalAltResult>> {
    rhai::serde::from_dynamic(v).map_err(|e| fail(format!("cannot read {} from the script: {}", v, e)))
}

/// A stable key for the journal. FNV-1a over the prompt and the options.
fn key_text(prompt: &str, opts_text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in prompt.as_bytes().iter().chain(opts_text.as_bytes()) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

fn key(prompt: &str, opts: &Map) -> String {
    key_text(prompt, &format!("{:?}", opts))
}

static JOURNAL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn journal_line(dir: &Path, entry: &Value) -> Result<(), String> {
    let _guard = JOURNAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = dir.join("journal.jsonl");
    let line = serde_json::to_string(entry).map_err(|e| e.to_string())?;
    let mut file = fs::OpenOptions::new().create(true).append(true).open(&path)
        .map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    writeln!(file, "{}", line).map_err(|e| format!("cannot write {}: {}", path.display(), e))
}

/// Validates one answer, writes its journal line immediately (so a crash after the call keeps it) and returns the value.
fn finish_call(
    dir: &Path,
    key: &str,
    phase: &str,
    label: &str,
    text: String,
    schema: Option<&Value>,
    spent: (f64, u64, String),
) -> Result<Value, String> {
    let value = match schema {
        Some(schema) => {
            let v: Value = serde_json::from_str(&text).map_err(|e| format!("answer is not JSON: {}", e))?;
            validate(schema, &v)?;
            v
        }
        None => Value::String(text),
    };
    journal_line(dir, &json!({"key": key, "phase": phase, "label": label, "value": value,
                              "eur": spent.0, "tokens": spent.1, "model": spent.2}))?;
    Ok(value)
}

/// True when the user asked this run to stop. `/workflow stop ID` writes the marker beside the journal, in this or
/// another process, so a running workflow sees it before its next agent.
fn stopped(st: &State) -> bool {
    st.cancel.load(Ordering::SeqCst) || st.dir.join("stop").is_file()
}

fn ensure_running(st: &State) -> Result<(), Box<EvalAltResult>> {
    if stopped(st) { Err(fail("workflow stopped")) } else { Ok(()) }
}

/// A workflow may not raise its own rights. The cluster and tool layer sees the user's safe policy, so `git push`,
/// `git merge` and package installs wait for a question that a workflow cannot answer.
fn workflow_ctx(ctx: &Ctx) -> Ctx {
    let mut c = ctx.clone();
    c.cfg["run_policy"] = json!("safe");
    c
}

/// Runs one agent and watches the stop marker beside the journal. A marker from another process sets the cancel flag,
/// so a running tool loop ends instead of waiting for the next top-level call.
/// Default per-step wall-clock ceiling (seconds) for workflow agent steps so one stalled branch never blocks forever.
const DEFAULT_STEP_TIMEOUT_SECS: u64 = 600;

fn step_timeout_secs(ctx: &Ctx, opts: Option<&Map>) -> u64 {
    step_timeout_from(&ctx.cfg["workflows"], opts)
}

/// `opts.timeout_secs` wins over `workflows.step_timeout_secs`, which wins over the default. 0 means no limit.
fn step_timeout_from(workflows: &Value, opts: Option<&Map>) -> u64 {
    if let Some(m) = opts {
        if let Some(v) = m.get("timeout_secs").and_then(|v| v.as_int().ok()) {
            return v.max(0) as u64;
        }
    }
    workflows["step_timeout_secs"].as_u64().unwrap_or(DEFAULT_STEP_TIMEOUT_SECS)
}

/// Keeps a cancelled step in the journal. The line has no `value`, so a resumed run does the call again.
fn record_stall(dir: &Path, prompt: &str, error: &str) -> Result<(), String> {
    journal_line(dir, &json!({"event": "stall", "prompt_key": key_text(prompt, ""), "error": error}))
}

#[cfg(test)]
mod step_timeout_tests {
    use super::*;

    #[test]
    fn step_timeout_secs_is_configurable() {
        assert_eq!(step_timeout_from(&json!({}), None), 600);
        assert_eq!(step_timeout_from(&json!({"step_timeout_secs": 30}), None), 30);
        let mut opts = Map::new();
        opts.insert("timeout_secs".into(), Dynamic::from(5_i64));
        assert_eq!(step_timeout_from(&json!({"step_timeout_secs": 30}), Some(&opts)), 5);
    }

    #[test]
    fn a_stall_is_journaled_and_not_resumed() {
        let dir = std::env::temp_dir().join(format!("penelope-stall-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        record_stall(&dir, "p", "step timed out after 5 seconds").unwrap();
        let text = fs::read_to_string(dir.join("journal.jsonl")).unwrap();
        assert!(text.contains("step timed out after 5 seconds"));
        assert!(load_resume(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}

fn run_with_stop(
    ctx: &Ctx,
    prompt: &str,
    model: Value,
    effort: &str,
    cancel: &Arc<AtomicBool>,
    stop: &Path,
    budget: (f64, f64),
) -> Result<String, String> {
    run_with_stop_timeout(ctx, prompt, model, effort, cancel, stop, budget, step_timeout_secs(ctx, None))
}

fn run_with_stop_timeout(
    ctx: &Ctx,
    prompt: &str,
    model: Value,
    effort: &str,
    cancel: &Arc<AtomicBool>,
    stop: &Path,
    budget: (f64, f64),
    timeout_secs: u64,
) -> Result<String, String> {
    if cancel.load(Ordering::SeqCst) || stop.is_file() {
        return Err("workflow stopped".to_string());
    }
    // Isolated per-step cancel flag so a single timed-out parallel branch never aborts sibling branches.
    let step_cancel = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let started = std::time::Instant::now();
    let watcher = {
        let cancel = cancel.clone();
        let step_cancel = step_cancel.clone();
        let timed_out = timed_out.clone();
        let stop = stop.to_path_buf();
        let done = done.clone();
        std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                if cancel.load(Ordering::SeqCst) || stop.is_file() {
                    cancel.store(true, Ordering::SeqCst);
                    step_cancel.store(true, Ordering::SeqCst);
                    break;
                }
                if timeout_secs > 0 && started.elapsed().as_secs() >= timeout_secs {
                    timed_out.store(true, Ordering::SeqCst);
                    step_cancel.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
        })
    };
    let out = crate::clusters::run_once_cancel(ctx, prompt, model, effort, &step_cancel, budget.0, budget.1);
    done.store(true, Ordering::SeqCst);
    let _ = watcher.join();
    if timed_out.load(Ordering::SeqCst) && !cancel.load(Ordering::SeqCst) {
        let error = format!("step timed out after {} seconds", timeout_secs);
        // The stop marker lies beside the journal, so its folder is the run folder.
        if let Some(dir) = stop.parent() {
            let _ = record_stall(dir, prompt, &error);
        }
        return Err(error);
    }
    out
}


fn load_resume(dir: &Path) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let Ok(text) = fs::read_to_string(dir.join("journal.jsonl")) else { return out };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if let (Some(k), Some(value)) = (v["key"].as_str(), v.get("value")) {
            out.insert(k.to_string(), value.clone());
        }
    }
    out
}

/// A `$ref` to another document is refused. The schema comes from the script, and a reference to `https://` or
/// `file://` would read a URL or a file outside the network and privacy layer.
struct NoRetrieve;

impl jsonschema::Retrieve for NoRetrieve {
    fn retrieve(&self, uri: &jsonschema::Uri<&str>) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err(format!("a workflow schema may not load {}", uri.as_str()).into())
    }
}

fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    let validator = jsonschema::options().with_retriever(NoRetrieve).build(schema).map_err(|e| format!("schema: {}", e))?;
    validator.validate(value).map_err(|e| format!("answer does not match the schema: {}", e))
}

fn opts_model(opts: &Map) -> (Value, String) {
    let model = opts.get("model").map(|v| v.to_string()).filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "worker".to_string());
    // No effort keeps the effort of the role's model; a named effort replaces it.
    let effort = opts.get("effort").map(|v| v.to_string()).unwrap_or_default();
    (Value::String(model), effort)
}

/// The schema is either a map or a JSON string. Rhai's `to_string()` of a map is not JSON, so the map goes through
/// serde instead of the textual path.
fn schema_of(opts: &Map) -> Result<Option<Value>, Box<EvalAltResult>> {
    let Some(raw) = opts.get("schema") else { return Ok(None) };
    let schema = if let Some(text) = raw.clone().try_cast::<ImmutableString>() {
        serde_json::from_str::<Value>(text.as_str())
            .map_err(|e| fail(format!("schema is not JSON: {}", e)))?
    } else {
        rhai::serde::from_dynamic::<Value>(raw)
            .map_err(|e| fail(format!("schema cannot be read: {}", e)))?
    };
    Ok(Some(schema))
}

/// Reads the run's `spent.jsonl`: one JSON line per booked model call, `key` names the step.
fn read_spent(file: &Path) -> Vec<Value> {
    fs::read_to_string(file)
        .map(|t| t.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
        .unwrap_or_default()
}

/// The euro, the billed tokens and the model with the most tokens of one step (`key`), or of the whole run when
/// `key` is empty. Only the meter lines of this run count: other chats working in the same folder never show up.
fn meter_spent(file: &Path, key: &str) -> (f64, u64, String) {
    let (mut eur, mut tokens) = (0.0f64, 0u64);
    let mut by_model: HashMap<String, u64> = HashMap::new();
    for line in read_spent(file) {
        if !key.is_empty() && line["key"].as_str() != Some(key) { continue; }
        eur += line["eur"].as_f64().unwrap_or(0.0);
        let t = line["in"].as_u64().unwrap_or(0) + line["out"].as_u64().unwrap_or(0);
        tokens += t;
        *by_model.entry(line["model"].as_str().unwrap_or("").to_string()).or_insert(0) += t;
    }
    let model = by_model.into_iter().max_by_key(|(_, t)| *t).map(|(m, _)| m).unwrap_or_default();
    (eur, tokens, model)
}

/// Sign of life: a metered step writes its last tool call into `running/KEY.json`, at most every two seconds,
/// so a person sees that a long step is not hanging. The text passes the same mask the journal uses for prompts.
pub(crate) fn note_tool_call(name: &str, args: &Value) {
    let Some(meter) = crate::cost::meter() else { return };
    static LAST_SEEN: std::sync::Mutex<Option<HashMap<String, std::time::Instant>>> = std::sync::Mutex::new(None);
    let target = ["path", "file", "command", "query", "target", "url", "dir", "pattern"]
        .iter().find_map(|k| args.get(*k).and_then(|v| v.as_str())).unwrap_or("");
    let (masked, _) = crate::privacy::mask(&format!("{name} {target}"));
    let last: String = masked.chars().take(120).collect();
    {
        let mut seen = LAST_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let map = seen.get_or_insert_with(HashMap::new);
        if map.get(&meter.key).is_some_and(|t| t.elapsed().as_secs_f64() < 2.0) { return; }
        map.insert(meter.key.clone(), std::time::Instant::now());
    }
    let Some(dir) = meter.file.parent() else { return };
    let path = dir.join("running").join(format!("{}.json", meter.key));
    let Ok(text) = fs::read_to_string(&path) else { return };   // only while the step is marked running
    let mut row: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"key": meter.key}));
    row["last"] = json!(last);
    row["last_at"] = json!(now_unix_secs());
    let _ = fs::write(&path, row.to_string());
}

/// The budget gate before the next step: it uses the sum of the run's own `spent.jsonl`, never the folder total.
fn budget_left(st: &State) -> Result<(), Box<EvalAltResult>> {
    let (spent_eur, spent_tokens, _) = meter_spent(&st.meter_file, "");
    if st.budget_eur > 0.0 && spent_eur >= st.budget_eur {
        return Err(fail(format!("budget of {:.4} EUR is used", st.budget_eur)));
    }
    if st.budget_tokens > 0 && spent_tokens >= st.budget_tokens {
        return Err(fail(format!("budget of {} tokens is used", st.budget_tokens)));
    }
    Ok(())
}

fn project(ctx: &Ctx) -> PathBuf {
    ctx.root.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| ctx.root.clone())
}

fn run_agent(st: &mut State, prompt: &str, opts: &Map) -> Result<Dynamic, Box<EvalAltResult>> {
    ensure_running(st)?;
    let label = opts.get("label").map(|v| v.to_string()).unwrap_or_default();
    let phase = opts.get("phase").map(|v| v.to_string()).unwrap_or_default();
    let worktree = opts.get("worktree").map(|v| v.as_bool().unwrap_or(false)).unwrap_or(false);
    let schema = schema_of(opts)?;
    let k = if st.loop_round > 0 {
        key_text(prompt, &format!("{:?}#loop{}", opts, st.loop_round))
    } else {
        key(prompt, opts)
    };
    if let Some(v) = st.resume.get(&k).cloned() {
        st.agents_done.fetch_add(1, Ordering::SeqCst);
        st.record_phase(&phase);
        return dynamic(v);
    }
    budget_left(st)?;
    st.record_phase(&phase);
    let step_phase = if phase.is_empty() { st.current_phase.clone() } else { phase.clone() };
    st.emit("step_start", json!({
        "key": k,
        "label": label,
        "phase": step_phase,
        "prompt": prompt.chars().take(200).collect::<String>(),
        "round": st.loop_round,
    }));
    let ctx = workflow_ctx(&st.ctx);
    let cancel = st.cancel.clone();
    let stop_path = st.dir.join("stop");
    let budget = (st.budget_eur, meter_spent(&st.meter_file, "").0);
    let (model, effort) = opts_model(opts);
    let mut kept = Value::Null;
    // `agent: "NAME"` (or `blob:`) gives the step to a stored blob: its folder, its model, its rights and its memory.
    let blob = opts.get("agent").or_else(|| opts.get("blob")).map(|v| v.to_string().trim().to_string()).filter(|s| !s.is_empty());
    let stopped = || cancel.load(Ordering::SeqCst) || stop_path.is_file();
    let slot_label = if label.is_empty() { prompt.to_string() } else { label.clone() };
    let slot = crate::governor::acquire(&ctx.cfg, crate::governor::Kind::Agent, &format!("workflow {}", st.id), &slot_label, &stopped,
        &mut |place| st.emit("step_waiting", json!({"key": k, "label": label, "phase": step_phase, "place": place})));
    let meter = crate::cost::Meter { file: st.meter_file.clone(), key: k.clone() };
    let text = match crate::cost::with_meter(meter, || -> Result<String, String> {
        if slot.is_none() {
            return Err("workflow stopped".to_string());
        }
        let _inside = crate::governor::adopt(true);
        if let Some(name) = blob {
            if worktree {
                return Err("agent and worktree do not go together: a blob works in its own folder".to_string());
            }
            if crate::agents::load(&st.ctx, &name).is_none() {
                return Err(format!("no stored agent '{}'. penelope agents list shows the blobs.", name));
            }
            let report = crate::agentchat::send_message_report(&st.ctx, &name, prompt, Some(cancel.as_ref()), &mut |_| {})
                .map_err(|e| format!("agent {}: {}", name, e))?;
            // A refused call means the step did not do its task: fail with the reason (Freigabe des Blobs oder /permissions).
            if !report.refused.is_empty() {
                return Err(format!("agent {}: {}: {}", name, crate::permissions::not_run_words(crate::i18n::of(&st.ctx.cfg)), report.refused.join(" · ")));
            }
            Ok(report.text)
        } else if worktree {
            let name = format!("wf-{}-{}-{}", st.id, if label.is_empty() { "part" } else { &label }, &k[..8]);
            // A resumed run names the same worktree as the failed run before it and continues there.
            let (path, branch) = crate::work::create_or_reuse(&project(&ctx), &name)
                .map_err(|e| format!("worktree: {}", e))?;
            let goal = format!("{}\n\nWork in this worktree. The check is hidden.", prompt);
            let out = crate::eval::with_task_cwd(&path, || {
                run_with_stop_timeout(&ctx, &goal, model.clone(), &effort, &cancel, &stop_path, budget, step_timeout_secs(&ctx, Some(opts)))
            });
            // The worktree stays: a build workflow must be able to inspect and use its result. The journal names it,
            // and a later step without a schema also finds the path in its prompt.
            kept = json!({"worktree": path.to_string_lossy(), "branch": branch});
            let mut text = out?;
            if schema.is_none() {
                text.push_str(&format!("\n\nworktree {} on branch {}", path.display(), kept["branch"].as_str().unwrap_or("")));
            }
            Ok(text)
        } else {
            run_with_stop_timeout(&ctx, prompt, model, &effort, &cancel, &stop_path, budget, step_timeout_secs(&ctx, Some(opts)))
        }
    }) {
        Ok(t) => t,
        Err(e) => {
            let (run_eur, run_tokens, _) = meter_spent(&st.meter_file, "");
            st.spent_eur = run_eur;
            st.spent_tokens = run_tokens;
            st.emit("step_failed", json!({
                "key": k,
                "label": label,
                "phase": step_phase,
                "error": e,
            }));
            return Err(fail(e));
        }
    };
    let (eur, step_tokens, step_model) = meter_spent(&st.meter_file, &k);
    let (run_eur, run_tokens, _) = meter_spent(&st.meter_file, "");
    st.spent_eur = run_eur;
    st.spent_tokens = run_tokens;
    let value = match schema {
        Some(schema) => {
            let v: Value = match serde_json::from_str(&text)
                .or_else(|e| crate::orch::extract_json(&text).ok_or(e))
            {
                Ok(v) => v,
                Err(e) => {
                    let msg = format!("answer is not JSON: {}", e);
                    st.emit("step_failed", json!({
                        "key": k,
                        "label": label,
                        "phase": step_phase,
                        "error": msg,
                    }));
                    return Err(fail(msg));
                }
            };
            if let Err(e) = validate(&schema, &v) {
                st.emit("step_failed", json!({
                    "key": k,
                    "label": label,
                    "phase": step_phase,
                    "error": e,
                }));
                return Err(fail(e));
            }
            v
        }
        None => Value::String(text),
    };
    let mut entry = json!({"key": k.clone(), "phase": phase, "label": label, "prompt": prompt, "value": value,
                           "eur": eur, "tokens": step_tokens, "model": step_model});
    if !kept.is_null() { entry["worktree"] = kept; }
    journal_line(&st.dir, &entry).map_err(|e| fail(e))?;
    if let Some(v) = entry.get("value") {
        st.resume.insert(k.clone(), v.clone());
    }
    st.agents_done.fetch_add(1, Ordering::SeqCst);
    st.emit("step_complete", json!({
        "key": k,
        "label": label,
        "phase": step_phase,
        "step_eur": eur,
        "step_tokens": step_tokens,
        "step_model": step_model,
    }));
    dynamic(entry["value"].clone())
}


/// Names a parallel branch in its failure marker: the label, else the start of the prompt, else the position.
fn branch_tag(label: &str, prompt: &str, index: usize) -> String {
    if !label.is_empty() {
        return label.to_string();
    }
    let start: String = prompt.trim().lines().next().unwrap_or("").chars().take(40).collect();
    if start.is_empty() { format!("branch #{}", index + 1) } else { start }
}

fn engine(state: Rc<RefCell<State>>) -> Engine {
    let mut e = Engine::new();
    // `Engine::new` loads `import "path"` from the file system and writes `print` and `debug` to stdout, which is the
    // TUI screen. A workflow has neither: an import fails, and print and debug go to the journal.
    e.set_module_resolver(rhai::module_resolvers::DummyModuleResolver::new());
    let s = state.clone();
    e.on_print(move |text| {
        if let Ok(st) = s.try_borrow() { let _ = journal_line(&st.dir, &json!({"log": text})); }
    });
    let s = state.clone();
    e.on_debug(move |text, _source, _pos| {
        if let Ok(st) = s.try_borrow() { let _ = journal_line(&st.dir, &json!({"log": text})); }
    });
    e.set_max_operations(10_000_000);
    e.set_max_expr_depths(64, 64);
    e.set_max_string_size(1_000_000);
    e.set_max_array_size(10_000);
    e.set_max_map_size(10_000);

    let s = state.clone();
    e.register_fn("agent", move |prompt: ImmutableString, opts: Map| -> Result<Dynamic, Box<EvalAltResult>> {
        let mut st = s.borrow_mut();
        run_agent(&mut st, prompt.as_str(), &opts)
    });

    let s = state.clone();
    e.register_fn("parallel", move |items: Array| -> Result<Array, Box<EvalAltResult>> {
        let mut st = s.borrow_mut();
        ensure_running(&st)?;
        let mut jobs = Vec::new();
        for item in items.iter() {
            let m = item.clone().try_cast::<Map>().ok_or_else(|| fail("parallel needs maps"))?;
            let prompt = m.get("prompt").map(|v| v.to_string()).unwrap_or_default();
            let opts = m.get("opts").and_then(|v| v.clone().try_cast::<Map>()).unwrap_or_default();
            let worktree = opts.get("worktree").map(|v| v.as_bool().unwrap_or(false)).unwrap_or(false);
            if worktree {
                return Err(fail("worktree is not supported inside parallel; use agent with worktree for each part"));
            }
            let schema = schema_of(&opts)?;
            let k = if st.loop_round > 0 {
                key_text(&prompt, &format!("{:?}#loop{}", opts, st.loop_round))
            } else {
                key(&prompt, &opts)
            };
            let label = opts.get("label").map(|v| v.to_string()).unwrap_or_default();
            let phase = opts.get("phase").map(|v| v.to_string()).unwrap_or_default();
            jobs.push((prompt, opts, schema, k, label, phase));
        }
        if jobs.len() > st.max_parallel {
            return Err(fail(format!("parallel is limited to {} agents", st.max_parallel)));
        }
        budget_left(&st)?;
        let ctx = workflow_ctx(&st.ctx);
        let cancel = st.cancel.clone();
        let stop = st.dir.join("stop");
        let budget = (st.budget_eur, meter_spent(&st.meter_file, "").0);
        let mut values: Vec<Option<Value>> = vec![None; jobs.len()];
        let mut handles = Vec::new();
        for (index, (prompt, opts, schema, k, label, phase)) in jobs.iter().enumerate() {
            if let Some(v) = st.resume.get(k) {
                st.agents_done.fetch_add(1, Ordering::SeqCst);
                values[index] = Some(v.clone());
                continue;
            }
            st.record_phase(phase);
            let step_phase = if phase.is_empty() { st.current_phase.clone() } else { phase.clone() };
            st.emit("step_start", json!({
                "key": k,
                "label": label,
                "phase": step_phase,
                "index": index,
                "parallel": true,
            }));
            let (model, effort) = opts_model(opts);
            let branch_timeout = step_timeout_secs(&ctx, Some(opts));
            let c = ctx.clone();
            let prompt = prompt.clone();
            let label = label.clone();
            let phase = phase.clone();
            let key = k.clone();
            let schema = schema.clone();
            let dir = st.dir.clone();
            let cancel = cancel.clone();
            let stop = stop.clone();
            let events = st.events.clone();
            let agents_done = st.agents_done.clone();
            let phases_snap = st.phases.clone();
            let spent_eur = st.spent_eur;
            let spent_tokens = st.spent_tokens;
            let nested = crate::governor::inside();
            let origin = crate::ask::thread_origin();
            let meter_file = dir.join("spent.jsonl");
            let meter = crate::cost::Meter { file: meter_file.clone(), key: k.clone() };
            handles.push(std::thread::spawn(move || -> Result<(usize, String, Value), (usize, String)> {
                let _outer = crate::governor::adopt(nested);
                crate::ask::adopt_origin(origin);
                let res = (|| -> Result<Value, String> {
                    let text = crate::cost::with_meter(meter, || run_with_stop_timeout(&c, &prompt, model, &effort, &cancel, &stop, budget, branch_timeout))?;
                    let spent = meter_spent(&meter_file, &key);
                    finish_call(&dir, &key, &phase, &label, text, schema.as_ref(), spent)
                })();
                match res {
                    Ok(value) => {
                        let done = agents_done.fetch_add(1, Ordering::SeqCst) + 1;
                        let spent = meter_spent(&meter_file, &key);
                        events.emit(
                            "step_complete",
                            "running",
                            None,
                            spent_eur,
                            spent_tokens,
                            done,
                            &step_phase,
                            &phases_snap,
                            json!({"key": key, "label": label, "phase": step_phase, "index": index, "parallel": true,
                                   "step_eur": spent.0, "step_model": spent.2}),
                        );
                        Ok((index, key, value))
                    }
                    Err(e) => {
                        let done = agents_done.load(Ordering::SeqCst);
                        events.emit(
                            "step_failed",
                            "running",
                            None,
                            spent_eur,
                            spent_tokens,
                            done,
                            &step_phase,
                            &phases_snap,
                            json!({"key": key, "label": label, "phase": step_phase, "index": index, "parallel": true, "error": e}),
                        );
                        Err((index, e))
                    }
                }
            }));
        }
        let mut out = vec![Value::Null; jobs.len()];
        let mut ok_count = values.iter().filter(|v| v.is_some()).count();
        let mut failed: Vec<(usize, String)> = Vec::new();
        let mut hard_error: Option<String> = None;
        for h in handles {
            match h.join() {
                Ok(Ok((index, key, value))) => {
                    st.resume.insert(key, value.clone());
                    out[index] = value;
                    ok_count += 1;
                }
                Ok(Err((index, e))) => {
                    // A stop and a used budget end the whole run; every other failure stays inside its branch.
                    if !stopped(&st) && !e.starts_with("BUDGET") {
                        failed.push((index, e));
                    } else {
                        hard_error.get_or_insert(e);
                    }
                }
                Err(_) => { hard_error.get_or_insert_with(|| "a parallel agent panicked".to_string()); }
            }
        }
        for (index, slot) in values.into_iter().enumerate() {
            if let Some(v) = slot { out[index] = v; }
        }
        let (run_eur, run_tokens, _) = meter_spent(&st.meter_file, "");
        st.spent_eur = run_eur;
        st.spent_tokens = run_tokens;
        if let Some(e) = hard_error {
            return Err(fail(e));
        }
        if !failed.is_empty() {
            if ok_count == 0 {
                return Err(fail(failed[0].1.clone()));
            }
            // Preserve completed sibling reports: a failed branch answers with a marker instead of its result.
            // The journal line has no `key` and no `value`, so a resumed run does the branch again.
            for (index, e) in failed {
                let (prompt, _, _, _, label, _) = &jobs[index];
                let tag = branch_tag(label, prompt, index);
                let kind = if e.starts_with("step timed out after ") { "TIMEOUT" } else { "ERROR" };
                let marker = format!("[{} in {}: {}]", kind, tag, e);
                journal_line(&st.dir, &json!({"event": "branch_failed", "index": index, "label": tag, "error": e, "result": marker}))
                    .map_err(|e| fail(e))?;
                out[index] = Value::String(marker);
            }
        }
        journal_line(&st.dir, &json!({"phase": "parallel", "results": out})).map_err(|e| fail(e))?;
        out.into_iter().map(dynamic).collect()
    });

    let s = state.clone();
    e.register_fn("pipeline", move |items: Array, stages: Array| -> Result<Array, Box<EvalAltResult>> {
        let mut st = s.borrow_mut();
        ensure_running(&st)?;
        let stage_maps: Vec<Map> = stages.iter()
            .map(|v| v.clone().try_cast::<Map>().ok_or_else(|| fail("pipeline stages need maps")))
            .collect::<Result<_, _>>()?;
        if items.len() > st.max_parallel {
            return Err(fail(format!("pipeline is limited to {} items", st.max_parallel)));
        }
        let mut specs = Vec::new();
        for stage in &stage_maps {
            let template = stage.get("prompt").map(|v| v.to_string()).unwrap_or_default();
            let (model, effort) = opts_model(stage);
            let schema = schema_of(stage)?;
            // Rhai maps are not Send. The thread gets plain JSON, and the key uses the same JSON text on every run.
            let opts_json = rhai::serde::from_dynamic::<Value>(&Dynamic::from_map(stage.clone()))
                .map_err(|e| fail(format!("pipeline stage: {}", e)))?;
            specs.push((template, model, effort, schema, opts_json));
        }
        budget_left(&st)?;
        let ctx = workflow_ctx(&st.ctx);
        let cancel = st.cancel.clone();
        let stop = st.dir.join("stop");
        let dir = st.dir.clone();
        let budget = (st.budget_eur, meter_spent(&st.meter_file, "").0);
        let resume = st.resume.clone();
        let events = st.events.clone();
        let agents_done = st.agents_done.clone();
        let phases_snap = st.phases.clone();
        let default_phase = st.current_phase.clone();
        let spent_eur = st.spent_eur;
        let spent_tokens = st.spent_tokens;
        let loop_round = st.loop_round;
        let mut handles = Vec::new();
        for (item_idx, item) in items.iter().enumerate() {
            let item = item.to_string();
            let specs = specs.clone();
            let c = ctx.clone();
            let resume = resume.clone();
            let dir = dir.clone();
            let cancel = cancel.clone();
            let stop = stop.clone();
            let events = events.clone();
            let agents_done = agents_done.clone();
            let phases_snap = phases_snap.clone();
            let default_phase = default_phase.clone();
            let nested = crate::governor::inside();
            let origin = crate::ask::thread_origin();
            handles.push(std::thread::spawn(move || -> Result<Vec<(String, String, String, Value)>, String> {
                let _outer = crate::governor::adopt(nested);
                crate::ask::adopt_origin(origin);
                let mut out = Vec::new();
                let mut current = item;
                for (stage_idx, (template, model, effort, schema, opts)) in specs.into_iter().enumerate() {
                    if stop.is_file() || cancel.load(Ordering::SeqCst) {
                        return Err("workflow stopped".to_string());
                    }
                    let prompt = template.replace("{item}", &current);
                    let k = if loop_round > 0 {
                        key_text(&prompt, &format!("{}#loop{}", opts, loop_round))
                    } else {
                        key_text(&prompt, &opts.to_string())
                    };
                    let label = opts["label"].as_str().unwrap_or("").to_string();
                    let phase = opts["phase"].as_str().unwrap_or("").to_string();
                    let step_phase = if phase.is_empty() { default_phase.clone() } else { phase.clone() };
                    let value = if let Some(v) = resume.get(&k) {
                        agents_done.fetch_add(1, Ordering::SeqCst);
                        v.clone()
                    } else {
                        events.emit(
                            "step_start",
                            "running",
                            None,
                            spent_eur,
                            spent_tokens,
                            agents_done.load(Ordering::SeqCst),
                            &step_phase,
                            &phases_snap,
                            json!({"key": k, "label": label, "phase": step_phase, "item_index": item_idx, "stage_index": stage_idx, "pipeline": true}),
                        );
                        let meter_file = dir.join("spent.jsonl");
                        let meter = crate::cost::Meter { file: meter_file.clone(), key: k.clone() };
                        let res = (|| -> Result<Value, String> {
                            let text = crate::cost::with_meter(meter, || run_with_stop(&c, &prompt, model, &effort, &cancel, &stop, budget))?;
                            let spent = meter_spent(&meter_file, &k);
                            finish_call(&dir, &k, &phase, &label, text, schema.as_ref(), spent)
                        })();
                        match res {
                            Ok(v) => {
                                let done = agents_done.fetch_add(1, Ordering::SeqCst) + 1;
                                events.emit(
                                    "step_complete",
                                    "running",
                                    None,
                                    spent_eur,
                                    spent_tokens,
                                    done,
                                    &step_phase,
                                    &phases_snap,
                                    json!({"key": k, "label": label, "phase": step_phase, "item_index": item_idx, "stage_index": stage_idx, "pipeline": true}),
                                );
                                v
                            }
                            Err(e) => {
                                events.emit(
                                    "step_failed",
                                    "running",
                                    None,
                                    spent_eur,
                                    spent_tokens,
                                    agents_done.load(Ordering::SeqCst),
                                    &step_phase,
                                    &phases_snap,
                                    json!({"key": k, "label": label, "phase": step_phase, "item_index": item_idx, "stage_index": stage_idx, "pipeline": true, "error": e}),
                                );
                                return Err(e);
                            }
                        }
                    };
                    current = value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string());
                    out.push((k, label, phase, value));
                }
                Ok(out)
            }));
        }
        let mut out = Array::new();
        let mut first_error: Option<String> = None;
        for h in handles {
            match h.join() {
                Ok(Ok(row)) => {
                    let mut values = Vec::new();
                    for (k, _label, _phase, value) in row {
                        st.resume.insert(k, value.clone());
                        values.push(value);
                    }
                    out.push(dynamic(json!(values))?);
                }
                Ok(Err(e)) => { first_error.get_or_insert(e); }
                Err(_) => { first_error.get_or_insert_with(|| "a pipeline agent panicked".to_string()); }
            }
        }
        let (run_eur, run_tokens, _) = meter_spent(&st.meter_file, "");
        st.spent_eur = run_eur;
        st.spent_tokens = run_tokens;
        if let Some(e) = first_error {
            return Err(fail(e));
        }
        journal_line(&st.dir, &json!({"phase": "pipeline"})).map_err(|e| fail(e))?;
        Ok(out)
    });


    let s = state.clone();
    e.register_fn("loop_until", move |ctx: NativeCallContext, condition: FnPtr, step: FnPtr, opts: Map|
        -> Result<Dynamic, Box<EvalAltResult>> {
        // `max` is the name the description of workflow_new used: a script that sends it means the same.
        let asked = match opts.get("max_iterations").or_else(|| opts.get("max")) {
            Some(v) => v.as_int().map_err(|kind| fail(format!("loop_until: max_iterations must be a whole number, not {}", kind)))?,
            None => 4,
        };
        let max = asked.clamp(1, MAX_LOOP_ROUNDS);
        if asked > max {
            let _ = journal_line(&s.borrow().dir, &json!({"log": format!("max_iterations {} is above the limit, the loop runs at most {} rounds", asked, max)}));
        }
        let mut result = Dynamic::UNIT;
        for round in 0..max {
            {
                let mut st = s.borrow_mut();
                ensure_running(&st)?;
                st.loop_round = round as u32 + 1;
                st.emit("loop_iteration", json!({"round": round + 1, "stage": "start"}));
            }
            result = step.call_within_context(&ctx, ())?;
            {
                let mut st = s.borrow_mut();
                st.loop_round = 0;
            }
            let verdict: Dynamic = condition.call_within_context(&ctx, (result.clone(),))?;
            let stop = verdict.as_bool().unwrap_or(false);
            let entry = json!({"phase": "loop", "round": round + 1, "result": value(&result)?, "stop": stop});
            let st = s.borrow();
            journal_line(&st.dir, &entry).map_err(|e| fail(e))?;
            st.emit("loop_iteration", json!({"round": round + 1, "stage": "end", "stop": stop}));
            if stop { break; }
        }
        Ok(result)
    });

    let s = state.clone();
    e.register_fn("ask", move |questions: Array| -> Result<Array, Box<EvalAltResult>> {
        let qs: Vec<Value> = questions.iter().map(value).collect::<Result<_, _>>()?;
        let mut st = s.borrow_mut();
        let Some(ask) = st.ask.as_mut() else { return Err(fail("no ask dialog is attached")); };
        let answers = ask(&qs).map_err(|e| fail(e))?;
        let entry = json!({"phase": "ask", "questions": qs, "answers": answers});
        journal_line(&st.dir, &entry).map_err(|e| fail(e))?;
        answers.iter().map(|a| dynamic(a.clone())).collect()
    });

    let s = state.clone();
    e.register_fn("phase", move |title: ImmutableString| {
        let mut st = s.borrow_mut();
        st.record_phase(title.as_str());
        let _ = journal_line(&st.dir, &json!({"phase": title.as_str()}));
        st.emit("phase", json!({"phase": title.as_str()}));
    });

    let s = state.clone();
    e.register_fn("log", move |text: ImmutableString| {
        let st = s.borrow();
        let _ = journal_line(&st.dir, &json!({"log": text.as_str()}));
    });

    // A line for the person in the chat that started the run, in the middle of the script.
    let s = state.clone();
    e.register_fn("notify", move |text: ImmutableString| {
        let st = s.borrow();
        let _ = journal_line(&st.dir, &json!({"log": text.as_str()}));
        progress(&st.ctx, &st.events.name, text.as_str(), &st.id);
    });

    let s = state.clone();
    e.register_fn("workflow", move |name: ImmutableString, args: Map| -> Result<Dynamic, Box<EvalAltResult>> {
        let (ctx, depth, remaining_eur, remaining_tokens, cancel) = {
            let st = s.borrow();
            if st.depth >= 1 { return Err(fail("a workflow may call only one level of workflows")); }
            ensure_running(&st)?;
            budget_left(&st)?;
            let eur = if st.budget_eur > 0.0 { (st.budget_eur - st.spent_eur).max(0.0) } else { 0.0 };
            let tokens = if st.budget_tokens > 0 { st.budget_tokens.saturating_sub(st.spent_tokens) } else { 0 };
            (workflow_ctx(&st.ctx), st.depth + 1, eur, tokens, st.cancel.clone())
        };
        let path = named_path(&ctx, name.as_str()).map_err(|e| fail(e))?;
        if !path.is_file() { return Err(fail(format!("no workflow at {}", path.display()))); }
        let value = rhai::serde::from_dynamic::<Value>(&Dynamic::from_map(args)).map_err(|e| fail(e.to_string()))?;
        let result = run_script(&ctx, &path, RunOptions {
            args: value, confirm: false, budget_eur: remaining_eur, budget_tokens: remaining_tokens, cancel,
            ..RunOptions::default()
        }, depth).map_err(|e| fail(e))?;
        {
            let mut st = s.borrow_mut();
            st.spent_eur += result.eur;
            st.spent_tokens += result.tokens;
        }
        dynamic(result.output)
    });

    e
}

/// The `ask::with_origin` key under which every model call of a workflow run is booked in `usage.json["runs"]`.
pub fn run_origin(id: &str) -> String {
    format!("workflow:{}", id)
}

fn run_script(ctx: &Ctx, path: &Path, options: RunOptions, depth: usize) -> Result<RunResult, String> {
    let script = fs::read_to_string(path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "workflow".to_string());
    let (id, dir) = match options.resume_id.clone().filter(|s| !s.trim().is_empty()) {
        Some(resume) => {
            let id = sanitize(&resume);
            let dir = ctx.root.join("workflows").join(&id);
            fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
            (id, dir)
        }
        None => new_run_dir(ctx, &name)?,
    };
    let origin = run_origin(&id);
    crate::ask::with_origin(&origin, || run_script_with_origin(ctx, path, options, depth, script, name, id, dir))
}

#[allow(clippy::too_many_arguments)]
fn run_script_with_origin(
    ctx: &Ctx,
    path: &Path,
    options: RunOptions,
    depth: usize,
    script: String,
    name: String,
    id: String,
    dir: PathBuf,
) -> Result<RunResult, String> {
    // First of all: a refused start must leave the living run alone, its stop marker too.
    let _mark = RunMark::claim(&dir, &id)?;
    // A stop marker from an earlier run is stale. A new run of the same id starts clean.
    let _ = fs::remove_file(dir.join("stop"));
    let _ = fs::remove_dir_all(dir.join("running"));
    let resume = load_resume(&dir);
    let started = now_unix_secs();
    let planned_agents = count_agents(&script);
    let events = EventSink {
        id: id.clone(),
        name: name.clone(),
        started,
        budget_eur: options.budget_eur,
        budget_tokens: options.budget_tokens,
        planned_agents,
        dir: dir.clone(),
        cb: options.on_event.clone(),
    };
    let state = Rc::new(RefCell::new(State {
        ctx: ctx.clone(),
        id: id.clone(),
        dir: dir.clone(),
        spent_eur: 0.0,
        spent_tokens: 0,
        budget_eur: options.budget_eur,
        budget_tokens: options.budget_tokens,
        meter_file: dir.join("spent.jsonl"),
        max_parallel: options.max_parallel.max(1).min(8),
        depth,
        loop_round: 0,
        cancel: options.cancel,
        resume,
        ask: options.ask,
        agents_done: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        current_phase: String::new(),
        phases: Vec::new(),
        events: events.clone(),
    }));
    if options.confirm {
        let text = plan_text(path, options.budget_eur)?;
        let mut st = state.borrow_mut();
        let Some(ask) = st.ask.as_mut() else { return Err("workflow needs a confirmation, but no ask dialog is attached".to_string()); };
        let answers = ask(&[json!({"question": format!("{}\nStart?", text), "kind": "yes_no"})])?;
        let yes = answers.first().and_then(|v| v.as_bool()).unwrap_or(false);
        if !yes { return Err("workflow not started: the user said no".to_string()); }
    }
    // The result of the try before is over. Kept, it would show a resumed run as failed while it works.
    let _ = fs::remove_file(dir.join("result.json"));
    // Only the outer run reports: a workflow it calls is a part of it.
    let _pulse = (depth == 0).then(|| Pulse::start(ctx, &name, &id, &dir)).flatten();
    let engine = engine(state.clone());
    let mut scope = Scope::new();
    scope.push_constant("args", dynamic(options.args).map_err(|e| e.to_string())?);
    scope.push_constant("budget", dynamic(json!({"eur": options.budget_eur, "tokens": options.budget_tokens})).map_err(|e| e.to_string())?);
    let ast = match engine.compile(&script) {
        Ok(ast) => ast,
        Err(e) => {
            let msg = format!("script {}: {}", path.display(), e);
            let st = state.borrow();
            st.events.emit(
                "run_finish",
                "failed",
                Some(now_unix_secs()),
                st.spent_eur,
                st.spent_tokens,
                st.agents_done.load(Ordering::SeqCst),
                &st.current_phase,
                &st.phases,
                json!({"ok": false, "error": msg}),
            );
            return Err(msg);
        }
    };
    let out = match engine.eval_ast_with_scope::<Dynamic>(&mut scope, &ast) {
        Ok(out) => out,
        Err(e) => {
            let msg = format!("workflow {}: {}", name, e);
            let st = state.borrow();
            let final_state = if stopped(&st) { "stopped" } else { "failed" };
            // A failed run leaves a result.json with ok:false so `workflow runs` and the run cards show `failed`
            // instead of keeping the run `open` forever (it used to be written only on success).
            let _ = fs::write(dir.join("result.json"), serde_json::to_string_pretty(&json!({
                "id": id, "ok": false, "state": final_state, "error": msg,
                "eur": st.spent_eur, "tokens": st.spent_tokens
            })).unwrap_or_default());
            st.events.emit(
                "run_finish",
                final_state,
                Some(now_unix_secs()),
                st.spent_eur,
                st.spent_tokens,
                st.agents_done.load(Ordering::SeqCst),
                &st.current_phase,
                &st.phases,
                json!({"ok": false, "error": msg}),
            );
            if depth == 0 && final_state == "failed" {
                let text = crate::i18n::pick(crate::i18n::of(&ctx.cfg),
                    format!("{}\nFinished steps are kept. Go on with: penelope workflow run {} --resume {} --yes", msg, name, id),
                    format!("{}\nFertige Schritte bleiben erhalten. Weiter mit: penelope workflow run {} --resume {} --yes", msg, name, id),
                    format!("{}\nLos pasos terminados se conservan. Sigue con: penelope workflow run {} --resume {} --yes", msg, name, id));
                tell_owner(ctx, &format!("Workflow {} failed", name), &text, &id);
            }
            return Err(msg);
        }
    };
    let st = state.borrow();
    let result = RunResult {
        id,
        output: value(&out).map_err(|e| e.to_string())?,
        eur: st.spent_eur,
        tokens: st.spent_tokens,
        journal: dir.join("journal.jsonl"),
    };
    fs::write(dir.join("result.json"), serde_json::to_string_pretty(&json!({
        "id": result.id, "output": result.output, "eur": result.eur, "tokens": result.tokens
    })).map_err(|e| e.to_string())?).map_err(|e| format!("cannot write result: {}", e))?;
    let output_preview: String = match &result.output {
        Value::String(s) => s.chars().take(2000).collect(),
        other => other.to_string().chars().take(2000).collect(),
    };
    st.events.emit(
        "run_finish",
        "done",
        Some(now_unix_secs()),
        result.eur,
        result.tokens,
        st.agents_done.load(Ordering::SeqCst),
        &st.current_phase,
        &st.phases,
        json!({"ok": true, "output": output_preview}),
    );
    Ok(result)
}

/// The script with comments blanked, and the inside of strings too unless `keep_strings`: a prompt that says "agent("
/// counts no call.
fn code_only(script: &str, keep_strings: bool) -> String {
    let (mut out, mut chars) = (String::new(), script.chars().peekable());
    while let Some(c) = chars.next() {
        match c {
            '"' | '`' | '\'' => {
                out.push(c);
                while let Some(n) = chars.next() {
                    if n == '\\' {
                        let e = chars.next().unwrap_or(' ');
                        if keep_strings { out.push(n); out.push(e); } else { out.push(' '); out.push(' '); }
                        continue;
                    }
                    if n == c { out.push(c); break; }
                    out.push(if keep_strings || n == '\n' { n } else { ' ' });
                }
            }
            '/' if chars.peek() == Some(&'/') => {
                out.push(' ');
                while let Some(&n) = chars.peek() { if n == '\n' { break; } chars.next(); out.push(' '); }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                out.push_str("  ");
                for n in chars.by_ref() { out.push(if n == '\n' { '\n' } else { ' ' }); if prev == '*' && n == '/' { break; } prev = n; }
            }
            _ => out.push(c),
        }
    }
    out
}

/// A lower bound of the agents a script starts: every `agent(` call, every `prompt:` entry and every item of a
/// `parallel([...])` list that is written out and holds neither. A loop or a list built at run time can start more.
pub fn count_agents(script: &str) -> usize {
    let code = code_only(script, false);
    let calls = Regex::new(r"\bagent\s*\(").unwrap().find_iter(&code).count();
    let prompts = Regex::new(r"\bprompt\s*:").unwrap().find_iter(&code).count();
    let mut plain = 0;
    let written = Regex::new(r"\bprompt\s*:|\bagent\s*\(").unwrap();
    for m in Regex::new(r"\bparallel\s*\(\s*\[").unwrap().find_iter(&code) {
        let (mut depth, mut item, mut has_item) = (1i32, String::new(), false);
        let mut items: Vec<String> = Vec::new();
        for c in code[m.end()..].chars() {
            match c {
                '[' | '(' | '{' => { depth += 1; item.push(c); has_item = true; }
                ']' | ')' | '}' => {
                    depth -= 1;
                    if depth == 0 { if has_item { items.push(std::mem::take(&mut item)); } break; }
                    item.push(c);
                }
                ',' if depth == 1 => { items.push(std::mem::take(&mut item)); has_item = false; }
                c => { if !c.is_whitespace() { has_item = true; } item.push(c); }
            }
        }
        plain += items.iter().filter(|i| !i.trim().is_empty() && !written.is_match(i)).count();
    }
    calls + prompts + plain
}

/// The text of every `agent("...")` call and every `prompt: "..."` entry, white space folded, 160 characters each. A
/// prompt that the script builds at run time is listed by its expression.
pub fn prompt_texts(script: &str) -> Vec<String> {
    let literal = Regex::new(r#"(?:\bagent\s*\(|\bprompt\s*:)\s*(?:"((?:[^"\\]|\\.)*)"|`([^`]*)`)"#).unwrap();
    let dynamic = Regex::new(r#"(?:\bagent\s*\(|\bprompt\s*:)\s*([^"`\s)}][^,)}]{0,80})"#).unwrap();
    let script = code_only(script, true);
    let mut found: Vec<(usize, String)> = Vec::new();
    for c in literal.captures_iter(&script) {
        let m = c.get(1).or_else(|| c.get(2)).unwrap();
        let text = m.as_str().replace("\\n", " ").replace("\\\"", "\"");
        found.push((c.get(0).unwrap().start(), text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect()));
    }
    for c in dynamic.captures_iter(&script) {
        found.push((c.get(0).unwrap().start(), format!("(built when it runs: {})", c[1].trim())));
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, t)| t).collect()
}

/// The lines of the prompts of a script for a dialog, numbered.
fn prompt_list(script: &str) -> String {
    let texts = prompt_texts(script);
    if texts.is_empty() { return "  (no prompt text written out in the script)".to_string(); }
    texts.iter().enumerate().map(|(i, t)| format!("  {}. {}", i + 1, t)).collect::<Vec<_>>().join("\n")
}

/// A short plan for the confirmation: what the script starts, at least, and the text of every prompt. The exact
/// number is only known while the script runs, so the number is a lower bound and the dialog says so.
pub fn plan_text(path: &Path, budget_eur: f64) -> Result<String, String> {
    let script = fs::read_to_string(path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "workflow".to_string());
    let loops = script.matches("loop_until(").count();
    Ok(format!(
        "Workflow {}\n  agent calls: at least {}\n  loop steps: {}\n  budget: {}\n  script: {} ({} lines)\n  prompts:\n{}",
        name, count_agents(&script), loops,
        if budget_eur > 0.0 { format!("{:.2} EUR", budget_eur) } else { "no euro limit".to_string() },
        path.display(), script.lines().count(), prompt_list(&script)
    ))
}

/// Run a saved workflow file.
pub fn run(ctx: &Ctx, path: &Path, options: RunOptions) -> Result<RunResult, String> {
    let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "workflow".to_string());
    let out = run_script(ctx, path, options, 0);
    // A run that ends writes one line to the inbox. A run the person declined at the confirmation is no run.
    match &out {
        Ok(r) => {
            let cost = format!("{:.4} EUR · {} tokens", r.eur, r.tokens);
            let _ = crate::inbox::push(ctx, "workflow_done", &format!("Workflow {} done", name), &cost, "", "workflow", &r.id);
            tell_owner(ctx, &format!("Workflow {} done", name), &cost, &r.id);
        }
        Err(e) if e.starts_with("workflow not started") || e.starts_with("workflow needs a confirmation") => {}
        Err(e) => { let _ = crate::inbox::push(ctx, "workflow_done", &format!("Workflow {} failed", name), e, "", "workflow", &name); }
    }
    out
}

/// More rounds than this are no loop with a goal any more.
const MAX_LOOP_ROUNDS: i64 = 100;
/// Minutes between two reports of a running workflow. `workflows.update_minutes` changes it, 0 turns them off.
const UPDATE_MINUTES: u64 = 10;

/// A message for the chat that started the run. The chat shows it as a card and its model reads it with the next turn.
/// Nothing happens when no chat started the run (a terminal).
fn tell_owner(ctx: &Ctx, title: &str, text: &str, id: &str) {
    if let Some((_, session)) = crate::permissions::owner_env(ctx) {
        let _ = crate::inbox::push(ctx, "message", title, &format!("{}: {}", title, text), &session, "workflow", id);
    }
}

/// A sign of life for the person: the chat that started the run shows it, without a chat everyone sees it. No model
/// reads it, so a run of many hours costs its chat no tokens.
fn progress(ctx: &Ctx, name: &str, text: &str, id: &str) {
    let session = crate::permissions::owner_env(ctx).map(|(_, s)| s).unwrap_or_default();
    let _ = crate::inbox::push(ctx, "workflow_progress", &format!("Workflow {}", name), text, &session, "workflow", id);
}

/// Says every few minutes that the run still works and on what. It reads the run folder only and calls no model.
struct Pulse(Arc<AtomicBool>);

impl Pulse {
    fn start(ctx: &Ctx, name: &str, id: &str, dir: &Path) -> Option<Pulse> {
        let minutes = ctx.cfg["workflows"]["update_minutes"].as_u64().unwrap_or(UPDATE_MINUTES).min(1440);
        (minutes > 0).then(|| Pulse::every(ctx, name, id, dir, std::time::Duration::from_secs(minutes * 60)))
    }

    fn every(ctx: &Ctx, name: &str, id: &str, dir: &Path, pause: std::time::Duration) -> Pulse {
        let over = Arc::new(AtomicBool::new(false));
        let (ctx, name, id, dir, flag) = (ctx.clone(), name.to_string(), id.to_string(), dir.to_path_buf(), over.clone());
        std::thread::spawn(move || {
            let began = std::time::Instant::now();
            let mut next = pause;
            while !flag.load(Ordering::SeqCst) {
                if began.elapsed() >= next {
                    next += pause;
                    progress(&ctx, &name, &pulse_text(&ctx, &dir, began.elapsed().as_secs() / 60), &id);
                }
                std::thread::sleep(std::time::Duration::from_millis(200).min(pause));
            }
        });
        Pulse(over)
    }
}

impl Drop for Pulse {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// "still working for 20 min · round 2 · 4 steps done · now: design-reviewer", from the journal and `running/`.
fn pulse_text(ctx: &Ctx, dir: &Path, minutes: u64) -> String {
    let lines: Vec<Value> = fs::read_to_string(dir.join("journal.jsonl")).unwrap_or_default().lines()
        .filter_map(|l| serde_json::from_str(l).ok()).collect();
    let done = lines.iter().filter(|v| v["key"].is_string()).count();
    let round = lines.iter().filter(|v| v["phase"] == "loop").filter_map(|v| v["round"].as_u64()).max();
    let now: Vec<String> = running_agents(dir).iter()
        .map(|a| a["label"].as_str().filter(|l| !l.is_empty()).unwrap_or("agent").to_string()).collect();
    let lang = crate::i18n::of(&ctx.cfg);
    let mut parts = vec![crate::i18n::pick(lang, format!("still working for {} min", minutes), format!("arbeitet noch, seit {} min", minutes),
                                           format!("sigue trabajando, desde hace {} min", minutes))];
    if let Some(r) = round { parts.push(crate::i18n::pick(lang, format!("rounds done: {}", r), format!("fertige Runden: {}", r), format!("rondas hechas: {}", r))); }
    parts.push(crate::i18n::pick(lang, format!("steps done: {}", done), format!("fertige Schritte: {}", done), format!("pasos hechos: {}", done)));
    if !now.is_empty() { parts.push(format!("{}: {}", crate::i18n::pick(lang, "now", "gerade", "ahora"), now.join(", "))); }
    parts.join(" · ")
}

/// A file in the run folder while the run lives: `run.json` with the process id. `run_cards` reads it, and a file whose
/// process is gone is a run that died.
struct RunMark(PathBuf);

impl RunMark {
    /// Marks the run as this process'. Refused while the process that `run.json` names still lives: two processes in one
    /// run folder would pay every open step twice and write the same files. The lock covers two starts at the same moment.
    fn claim(dir: &Path, id: &str) -> Result<RunMark, String> {
        let _lock = crate::fslock::Lock::take(dir, "run.lock")
            .map_err(|e| format!("workflow not started: the run {} cannot be claimed ({})", id, e))?;
        let path = dir.join("run.json");
        let owner = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v["pid"].as_u64().map(|pid| (pid as u32, v["pid_start"].as_u64())));
        if let Some((pid, _)) = owner.filter(|(pid, start)| crate::ask::same_process(*pid, *start)) {
            return Err(format!("workflow not started: the run {} is still working (process {}). See it with: penelope workflow runs", id, pid));
        }
        let _ = fs::write(&path, json!({"pid": std::process::id(), "pid_start": crate::ask::pid_start(std::process::id())}).to_string());
        Ok(RunMark(path))
    }
}

impl Drop for RunMark {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// How long a finished run stays on the run cards, in seconds.
const RECENT_SECS: u64 = 600;

fn age_secs(path: &Path) -> Option<u64> {
    fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| std::time::SystemTime::now().duration_since(t).ok()).map(|d| d.as_secs())
}

/// The workflow runs for the run cards: the ones that live now (`running`), and the ones that finished
/// (`done`) or were stopped (`stopped`) in the last 10 minutes. Each row: id, the saved script's name, the phase the
/// journal names last, the agents that finished, the agents the script holds, the euro so far, the state and the
/// start (the creation of the run folder).
pub fn live_runs(ctx: &Ctx) -> Vec<Value> {
    let dir = ctx.root.join("workflows");
    let Ok(entries) = fs::read_dir(&dir) else { return Vec::new() };
    let mut out = Vec::new();
    static SHAPE: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    let id_shape = SHAPE.get_or_init(|| regex::Regex::new(r"^(.*)-\d{4}-\d{2}-\d{2}-\d{6}-\d{3}(?:-\d+)?$").ok()).as_ref();
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_dir() { continue; }
        let finished = p.join("result.json").is_file();
        let failed = finished && fs::read_to_string(p.join("result.json")).ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .map(|v| v["ok"].as_bool() == Some(false)).unwrap_or(false);
        // A finished run needs no look at its process (on some systems that starts a program).
        let alive = !finished && fs::read_to_string(p.join("run.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v["pid"].as_u64().map(|pid| crate::ask::same_process(pid as u32, v["pid_start"].as_u64()))).unwrap_or(false);
        let recent = |f: &str| age_secs(&p.join(f)).map(|a| a <= RECENT_SECS).unwrap_or(false);
        let state = if alive && !finished { "running" }
            else if finished && failed && recent("result.json") { "failed" }
            else if finished && !failed && recent("result.json") { "done" }
            else if !finished && p.join("stop").is_file() && recent("journal.jsonl") { "stopped" }
            else { continue };
        let id = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let (mut phase, mut agents, mut eur) = (String::new(), 0u32, 0.0);
        for line in fs::read_to_string(p.join("journal.jsonl")).unwrap_or_default().lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
            if v.get("key").is_some() {
                agents += 1;
                eur += v["eur"].as_f64().unwrap_or(0.0);
                if let Some(ph) = v["phase"].as_str().filter(|x| !x.is_empty()) { phase = ph.to_string(); }
            } else if let Some(ph) = v["phase"].as_str().filter(|x| !x.is_empty() && !matches!(*x, "parallel" | "pipeline" | "loop" | "ask")) {
                phase = ph.to_string();
            }
        }
        // The saved script of the run: the id is NAME-DATE-TIME; the name is what stands before the date.
        let name = id_shape.as_ref().and_then(|re| re.captures(&id).map(|c| c[1].to_string())).unwrap_or_default();
        let total = fs::read_to_string(ctx.root.join("workflows").join(format!("{}.rhai", name))).map(|t| count_agents(&t) as u32).unwrap_or(0);
        let started = fs::metadata(&p).and_then(|m| m.created().or_else(|_| m.modified())).ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
        out.push(json!({"id": id, "name": name, "phase": phase, "done": agents, "total": total.max(agents), "eur": eur, "state": state, "started": started}));
    }
    out
}

/// The file of a saved workflow. A name is letters, digits, `-` and `_`, so `/tmp/x` or `../../x` cannot reach a
/// script outside `.penelope/workflows`.
pub(crate) fn named_path(ctx: &Ctx, name: &str) -> Result<PathBuf, String> {
    let ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        return Err(format!("a workflow name is letters, digits, - and _, got {:?}", name));
    }
    Ok(ctx.root.join("workflows").join(format!("{}.rhai", name)))
}

/// Run a saved workflow by name under `.penelope/workflows`.
pub fn run_named(ctx: &Ctx, name: &str, options: RunOptions) -> Result<RunResult, String> {
    let path = named_path(ctx, name)?;
    if !path.is_file() {
        return Err(format!("no workflow named {} at {}", name, path.display()));
    }
    run(ctx, &path, options)
}

/// The saved workflows as text, one per line, one line with the way to make the first when there is none.
pub fn list_text(ctx: &Ctx) -> String {
    let names = list(ctx);
    if names.is_empty() {
        return "no workflow yet. Ask Penelope in the chat to write one (the tool workflow_new), or save a Rhai script as .penelope/workflows/NAME.rhai and start it with penelope workflow run NAME.".to_string();
    }
    names.join("\n")
}

/// The saved workflows.
pub fn list(ctx: &Ctx) -> Vec<String> {
    let dir = ctx.root.join("workflows");
    let Ok(entries) = fs::read_dir(&dir) else { return Vec::new() };
    let mut out: Vec<String> = entries.flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("rhai") {
                p.file_stem().map(|s| s.to_string_lossy().to_string())
            } else { None }
        })
        .collect();
    out.sort();
    out
}

/// The runs on disk, newest first, with `done`, `stopped` or `open`.
pub fn runs(ctx: &Ctx) -> Vec<(String, String)> {
    let dir = ctx.root.join("workflows");
    let Ok(entries) = fs::read_dir(&dir) else { return Vec::new() };
    let mut out: Vec<(String, String, std::time::SystemTime)> = entries.flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_dir() || !p.join("journal.jsonl").is_file() { return None; }
            let id = p.file_name()?.to_string_lossy().to_string();
            let state = if p.join("result.json").is_file() {
                let ok = fs::read_to_string(p.join("result.json")).ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .map(|v| v["ok"].as_bool() != Some(false)).unwrap_or(true);
                if ok { "done" } else { "failed" }
            } else if p.join("stop").is_file() { "stopped" } else { "open" };
            let at = fs::metadata(p.join("journal.jsonl")).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            Some((id, state.to_string(), at))
        })
        .collect();
    out.sort_by(|a, b| b.2.cmp(&a.2));
    out.into_iter().map(|(id, state, _)| (id, state)).collect()
}

/// The journal of one run.
pub fn status(ctx: &Ctx, id: &str) -> Result<String, String> {
    let dir = ctx.root.join("workflows").join(sanitize(id));
    let journal = dir.join("journal.jsonl");
    if !journal.is_file() { return Err(format!("no workflow run {} at {}", id, journal.display())); }
    fs::read_to_string(&journal).map_err(|e| e.to_string())
}

/// Ask a running workflow to stop before the next agent.
pub fn stop(ctx: &Ctx, id: &str) -> Result<String, String> {
    let dir = ctx.root.join("workflows").join(sanitize(id));
    if !dir.is_dir() { return Err(format!("no workflow run {}", id)); }
    if dir.join("result.json").is_file() {
        return Err(format!("workflow {} has already finished", id));
    }
    fs::write(dir.join("stop"), b"1").map_err(|e| e.to_string())?;
    Ok(format!("workflow {} will stop before the next agent and checks the marker inside a running one", id))
}

/// The workflow a run belongs to: `NAME-YYYY-MM-DD-HHMMSS-mmm`, with an optional `-n` for a second run in the same millisecond.
fn run_name(id: &str) -> Option<String> {
    static SHAPE: std::sync::OnceLock<Option<Regex>> = std::sync::OnceLock::new();
    let re = SHAPE.get_or_init(|| Regex::new(r"^(.*)-\d{4}-\d{2}-\d{2}-\d{6}-\d{3}(?:-\d+)?$").ok()).as_ref()?;
    re.captures(id).map(|c| c[1].to_string())
}

/// The checks a script passes before it is saved or drafted: not empty, not too large, it parses in Rhai and it starts an agent.
fn check_script(script: &str) -> Result<(), String> {
    if script.trim().is_empty() {
        return Err("the script is empty. Send the Rhai script.".to_string());
    }
    if script.len() > MAX_SCRIPT {
        return Err(format!("the script is larger than {} KB.", MAX_SCRIPT / 1024));
    }
    Engine::new_raw().compile(script).map_err(|e| format!("the script does not parse: {}", e))?;
    if !(["agent(", "parallel(", "pipeline(", "workflow("].iter().any(|c| script.contains(c))) {
        return Err("A workflow starts agents: the script calls agent, parallel, pipeline or workflow.".to_string());
    }
    Ok(())
}

/// The description (the first `//` line that is no header line) and the round limit (`// max_rounds: N`) of a script.
fn header_of(script: &str) -> (String, Option<u32>) {
    let (mut description, mut max_rounds) = (String::new(), None);
    for line in script.lines() {
        let Some(text) = line.trim().strip_prefix("//") else { continue };
        let text = text.trim();
        if let Some(n) = text.strip_prefix("max_rounds:") {
            if max_rounds.is_none() {
                max_rounds = n.trim().parse::<u32>().ok();
            }
        } else if description.is_empty() && !text.is_empty() {
            description = text.to_string();
        }
    }
    (description, max_rounds)
}

/// The script with its header as the first lines: `// description` and `// max_rounds: N`. The old header lines are taken
/// out; the rest of the script stays as it is.
fn with_header(script: &str, description: &str, max_rounds: Option<u32>) -> String {
    let mut lines = Vec::new();
    if !description.is_empty() {
        lines.push(format!("// {}", description));
    }
    if let Some(n) = max_rounds {
        lines.push(format!("// max_rounds: {}", n));
    }
    let mut dropped_description = false;
    for line in script.lines() {
        if let Some(text) = line.trim().strip_prefix("//") {
            let text = text.trim();
            if text.starts_with("max_rounds:") {
                continue;
            }
            if !dropped_description && !text.is_empty() {
                dropped_description = true;
                continue;
            }
        }
        lines.push(line.to_string());
    }
    format!("{}\n", lines.join("\n"))
}

/// One saved workflow: its script, the description and round limit of its header, its newest runs and whether one of
/// them runs now. The name is checked like every workflow name.
pub fn get(ctx: &Ctx, name: &str) -> Result<Value, String> {
    let path = named_path(ctx, name)?;
    let script = fs::read_to_string(&path).map_err(|_| format!("no workflow named {} at {}", name, path.display()))?;
    let (description, max_rounds) = header_of(&script);
    let history: Vec<Value> = runs(ctx).into_iter()
        .filter(|(id, _)| run_name(id).as_deref() == Some(name))
        .take(10)
        .map(|(id, state)| json!({"id": id, "state": state}))
        .collect();
    let running = live_runs(ctx).iter().any(|r| r["name"].as_str() == Some(name) && r["state"].as_str() == Some("running"));
    Ok(json!({
        "name": name, "description": description, "script": script, "max_rounds": max_rounds,
        "path": path.display().to_string(), "last_run": history.first().cloned().unwrap_or(Value::Null),
        "running": running, "runs": history,
    }))
}

/// Saves a workflow as `.penelope/workflows/NAME.rhai`, new or changed in place. The script must parse and start an agent.
/// The header lines are written from `description` and `max_rounds`; without them the header of the script is kept.
pub fn save(ctx: &Ctx, name: &str, script: &str, description: Option<&str>, max_rounds: Option<u32>) -> Result<Value, String> {
    let path = named_path(ctx, name)?;
    check_script(script)?;
    let (old_description, old_rounds) = header_of(script);
    let description = match description {
        Some(d) => d.split_whitespace().collect::<Vec<_>>().join(" "),
        None => old_description,
    };
    let max_rounds = max_rounds.or(old_rounds);
    if max_rounds == Some(0) || max_rounds.map(i64::from).is_some_and(|n| n > MAX_LOOP_ROUNDS) {
        return Err(format!("max_rounds is between 1 and {}", MAX_LOOP_ROUNDS));
    }
    let text = with_header(script, &description, max_rounds);
    check_script(&text)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
    }
    crate::fslock::write_atomic(&path, text.as_bytes()).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    Ok(json!({"name": name, "path": path.display().to_string(), "saved": true}))
}

/// Deletes a saved workflow. Its running runs get the stop marker first and their journals stay.
pub fn delete(ctx: &Ctx, name: &str) -> Result<Value, String> {
    let path = named_path(ctx, name)?;
    if !path.is_file() {
        return Err(format!("no workflow named {} at {}", name, path.display()));
    }
    let mut stopped = Vec::new();
    for run in live_runs(ctx) {
        if run["name"].as_str() == Some(name) && run["state"].as_str() == Some("running") {
            let id = run["id"].as_str().unwrap_or("").to_string();
            stop(ctx, &id)?;
            stopped.push(id);
        }
    }
    fs::remove_file(&path).map_err(|e| format!("cannot delete {}: {}", path.display(), e))?;
    Ok(json!({"name": name, "deleted": true, "stopped": stopped}))
}

/// The model of a draft: the worker role when it is configured, else the main model.
pub(crate) fn draft_model(ctx: &Ctx) -> Result<Value, String> {
    [&ctx.cfg["roles"]["worker"], &ctx.cfg["main"]].into_iter().find(|m| m.is_object()).cloned()
        .ok_or_else(|| "no model for the draft: set main or roles.worker".to_string())
}

/// The JSON object of a model answer. Code fences and text around the object are tolerated.
fn draft_json(text: &str) -> Result<Value, String> {
    let (start, end) = match (text.find('{'), text.rfind('}')) {
        (Some(s), Some(e)) if e > s => (s, e),
        _ => return Err("the answer holds no JSON object".to_string()),
    };
    serde_json::from_str(&text[start..=end]).map_err(|e| format!("the answer is not JSON: {}", e))
}

/// A name a model wrote, made safe: lower case letters, digits, `-` and `_`, at most 40; `draft` when nothing is left.
fn draft_name(text: &str) -> String {
    let clean: String = text.trim().to_ascii_lowercase().chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .take(40).collect();
    let clean = clean.trim_matches('-');
    if clean.is_empty() { "draft".to_string() } else { clean.to_string() }
}

/// Asks the draft model, reads its JSON answer and checks it with `check`. A problem goes back to the model once, with
/// the error. A second problem is the error of the draft. A failed request ends at once.
pub(crate) fn draft_with_retry(ctx: &Ctx, system: &str, prompt: &str, check: &dyn Fn(&Value) -> Result<Value, String>) -> Result<Value, String> {
    let model = draft_model(ctx)?;
    let mut history = vec![crate::llm::user_message(prompt)];
    let mut problem = String::new();
    for _ in 0..2 {
        if !problem.is_empty() {
            history.push(crate::llm::user_message(&format!("That did not work: {}. Send the corrected JSON object only.", problem)));
        }
        let reply = crate::llm::chat(&model, system, &history, &[])?;
        match draft_json(&reply.text).and_then(|v| check(&v)) {
            Ok(draft) => return Ok(draft),
            Err(e) => {
                problem = e;
                history.push(reply.message);
            }
        }
    }
    Err(format!("the draft did not work after a retry: {}", problem))
}

/// A workflow draft from the model, checked like a saved script. The name is `name` when given, else the one the model wrote.
fn draft_check(ctx: &Ctx, v: &Value, name_hint: Option<&str>) -> Result<Value, String> {
    let name = match name_hint {
        Some(n) => n.to_string(),
        None => draft_name(v["name"].as_str().unwrap_or("")),
    };
    named_path(ctx, &name)?;
    let script = v["script"].as_str().unwrap_or("").trim().to_string();
    check_script(&script)?;
    let description = v["description"].as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    let max_rounds = v["max_rounds"].as_u64().filter(|n| (1..=MAX_LOOP_ROUNDS as u64).contains(n)).map(|n| n as u32);
    let summary = v["summary"].as_str().unwrap_or("").trim().to_string();
    Ok(json!({"name": name, "description": description, "script": script, "max_rounds": max_rounds, "summary": summary}))
}

const DRAFT_SYSTEM: &str = "You write Rhai workflows for Penelope. A workflow is a short Rhai script that starts agents with agent(prompt, options), \
parallel(...), pipeline(...), workflow(name, args) and loop_until(...). The script has no file, network or process access and cannot print. \
Answer with one JSON object only, no other text: {\"name\": \"lower case letters, digits, - or _\", \"description\": \"one line\", \"script\": \"the Rhai script\", \"max_rounds\": a number or null, \"summary\": \"one sentence on what you changed\"}.";

/// A draft of a workflow for the person to read: the name, description, script and round limit the model wrote for the
/// instruction. It is checked like a saved script. Nothing is saved.
pub fn ai_draft(ctx: &Ctx, name: Option<&str>, instruction: &str, current_script: Option<&str>) -> Result<Value, String> {
    let instruction = instruction.trim();
    if instruction.is_empty() {
        return Err("ai_draft needs an instruction.".to_string());
    }
    if let Some(n) = name {
        named_path(ctx, n)?;
    }
    let mut prompt = format!("Instruction:\n{}\n", instruction);
    if let Some(n) = name {
        prompt.push_str(&format!("Name: {}\n", n));
    }
    if let Some(s) = current_script.filter(|s| !s.trim().is_empty()) {
        prompt.push_str(&format!("\nCurrent script:\n{}\n", s));
    }
    draft_with_retry(ctx, DRAFT_SYSTEM, &prompt, &|v: &Value| draft_check(ctx, v, name))
}

/// The id of a new run: name, date and time to the millisecond. `create_dir` is atomic, so two runs in the same
/// millisecond get `-2`, `-3` and never share a journal.
fn new_run_dir(ctx: &Ctx, name: &str) -> Result<(String, PathBuf), String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let (secs, ms) = (now.as_secs(), now.subsec_millis());
    let day = crate::sessions::stamp(secs);
    let base = format!("{}-{}{:02}-{:03}", sanitize(name), sanitize(&day.replace(':', "")), secs % 60, ms);
    let parent = ctx.root.join("workflows");
    fs::create_dir_all(&parent).map_err(|e| format!("cannot make {}: {}", parent.display(), e))?;
    for n in 1..1000 {
        let id = if n == 1 { base.clone() } else { format!("{}-{}", base, n) };
        let dir = parent.join(&id);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot make {}: {}", dir.display(), e)),
        }
    }
    Err(format!("no free run id for {}", base))
}

fn sanitize(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect()
}

// ----- Model tools: a workflow written and started from the chat

const MAX_SCRIPT: usize = 64 * 1024;

pub const WF_NO: &str = "No";
pub const WF_SAVE: &str = "Save it";
pub const WF_SAVE_RUN: &str = "Save and run it";
pub const WF_RUN: &str = "Run it";

fn answer_label(reply: &crate::ask::Reply) -> String {
    match reply {
        crate::ask::Reply::Answers(a) => a.first().and_then(|a| a.labels.first()).cloned().unwrap_or_default(),
        _ => String::new(),
    }
}

fn ask_here(ctx: &Ctx) -> impl Fn(&[crate::ask::Question]) -> crate::ask::Reply + '_ {
    move |qs| crate::ask::ask_confirm(qs, crate::ask::timeout_secs(ctx))
}

/// The model tool `workflow_new`: a Rhai script that drives agents, saved under `.penelope/workflows/NAME.rhai` after
/// a syntax check and the person's yes. "Save and run it" starts it right away with the same rules as `workflow_run`.
pub fn new_tool(ctx: &Ctx, args: &Value) -> String {
    if autonomous(ctx, own_chat_here(), crate::gates::snapshot().is_some()) {
        return new_tool_with(ctx, args, true, &|_| said(WF_SAVE), &spawn_run);
    }
    new_tool_with(ctx, args, crate::ask::main_turn_here() && crate::ask::available(), &ask_here(ctx), &spawn_run)
}

/// The person switched the questions off (`approvals` "none"), so their own chat saves and starts a workflow without one.
/// A chat that read outside text still asks: a web page must not start agents. Subagents never pass here.
fn autonomous(ctx: &Ctx, main_turn: bool, tainted: bool) -> bool {
    main_turn && !tainted && crate::config::approvals_none(&ctx.cfg)
}

/// The turn of the person's own chat. `main_turn_here` reads the environment, and an agent that runs on a thread of the
/// same process inherits that one: its role, its part and its actor tell it apart.
fn own_chat_here() -> bool {
    crate::ask::main_turn_here() && crate::route::current_role() == "lead" && crate::clusters::current_part().is_none()
        && !crate::cursor::current().autonomous
}

fn said(label: &str) -> crate::ask::Reply {
    crate::ask::Reply::Answers(vec![crate::ask::Answer { labels: vec![label.to_string()], text: None, closed: false }])
}

type Spawn<'a> = dyn Fn(&Ctx, &str, &Value, f64) -> Result<String, String> + 'a;

pub fn new_tool_with(ctx: &Ctx, args: &Value, can_ask: bool, ask: &dyn Fn(&[crate::ask::Question]) -> crate::ask::Reply, spawn: &Spawn<'_>) -> String {
    let name = args["name"].as_str().unwrap_or("").trim().to_string();
    let path = match named_path(ctx, &name) { Ok(p) => p, Err(e) => return format!("NOT saved. {}", e) };
    let description = args["description"].as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    let script = args["script"].as_str().unwrap_or("");
    if script.trim().is_empty() { return "NOT saved. script is empty. Send the Rhai script.".to_string(); }
    if script.len() > MAX_SCRIPT { return format!("NOT saved. The script is larger than {} KB.", MAX_SCRIPT / 1024); }
    if let Err(e) = Engine::new_raw().compile(script) {
        return format!("NOT saved. The script does not parse: {}", e);
    }
    if !script.contains("agent(") && !script.contains("parallel(") && !script.contains("pipeline(") && !script.contains("workflow(") {
        return "NOT saved. A workflow starts agents: the script calls agent, parallel, pipeline or workflow.".to_string();
    }
    if path.exists() && args["overwrite"].as_bool() != Some(true) {
        return format!("NOT saved. A workflow named {} exists. Choose another name or send overwrite true.", name);
    }
    if !can_ask { return "NOT saved. Only the main turn with a dialog can save a workflow.".to_string(); }
    let budget = args["budget_eur"].as_f64().filter(|b| b.is_finite() && *b >= 0.0).unwrap_or(1.0);
    let agents = count_agents(script);
    let q = crate::ask::Question::plain(format!("Penelope wrote the workflow {}{}.\nAgent calls: at least {} · loops: {} · budget of a run: {} · script: {} lines\nPrompts:\n{}\n\n\
Which fits: \"{}\" if you want to read the file before it runs, \"{}\" if the prompts above are what you want now, \"{}\" if they are not.",
                          name, if description.is_empty() { String::new() } else { format!(" ({})", description) }, agents,
                          script.matches("loop_until(").count(), if budget > 0.0 { format!("{:.2} EUR", budget) } else { "no euro limit".to_string() },
                          script.lines().count(), prompt_list(script), WF_SAVE, WF_SAVE_RUN, WF_NO),
        "Workflow".to_string(),
        vec![
            crate::ask::Opt { label: WF_NO.to_string(), description: "nothing is saved".to_string() },
            crate::ask::Opt { label: WF_SAVE.to_string(), description: format!("save .penelope/workflows/{}.rhai", name) },
            crate::ask::Opt { label: WF_SAVE_RUN.to_string(), description: "save and start a run in the background".to_string() },
        ],
        false, false);
    let choice = answer_label(&ask(std::slice::from_ref(&q)));
    if choice != WF_SAVE && choice != WF_SAVE_RUN {
        return format!("NOT saved. The person did not agree to the workflow {}.", name);
    }
    if let Some(dir) = path.parent() { let _ = fs::create_dir_all(dir); }
    if let Err(e) = fs::write(&path, script) { return format!("NOT saved. cannot write {}: {}", path.display(), e); }
    let saved = format!("workflow {} saved: {}", name, path.display());
    if choice == WF_SAVE_RUN {
        return match spawn(ctx, &name, &args["args"], budget) {
            Ok(started) => format!("{}\n{}", saved, started),
            Err(e) => format!("{}\nThe run did not start: {}", saved, e),
        };
    }
    format!("{}\nStart it with workflow_run or penelope workflow run {}.", saved, name)
}

/// A line the person typed in a team chat: `/workflow NAME [input]` starts the saved workflow NAME. The person's own
/// command is the yes, so nothing asks again. None when the line is no workflow command.
pub fn team_command(ctx: &Ctx, text: &str) -> Option<Result<String, String>> {
    let rest = text.trim().strip_prefix("/workflow")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim();
    let (name, input) = rest.split_once(char::is_whitespace).map(|(n, i)| (n, i.trim())).unwrap_or((rest, ""));
    let lang = crate::i18n::of(&ctx.cfg);
    let stored = || {
        let known = list(ctx);
        let names = if known.is_empty() { crate::i18n::pick(lang, "none", "keiner", "ninguno").to_string() } else { known.join(", ") };
        format!("{}: {}.", crate::i18n::pick(lang, "Stored", "Gespeichert", "Guardados"), names)
    };
    if name.is_empty() {
        let usage = crate::i18n::pick(lang, "/workflow NAME [INPUT] starts a stored workflow.", "/workflow NAME [Eingabe] startet einen gespeicherten Workflow.",
                                      "/workflow NOMBRE [ENTRADA] inicia un workflow guardado.");
        return Some(Err(format!("{} {}", usage, stored())));
    }
    let path = match named_path(ctx, name) { Ok(p) => p, Err(e) => return Some(Err(e)) };
    if !path.is_file() {
        let missing = crate::i18n::pick(lang, "No workflow named", "Kein Workflow namens", "No hay ningún workflow llamado");
        return Some(Err(format!("{} {}. {}", missing, name, stored())));
    }
    let args = if input.is_empty() { json!({}) } else { json!({"input": input}) };
    Some(spawn_run(ctx, name, &args, 1.0))
}

/// `team_command` inside a team chat: the person's line and the start (or the reason it did not start) land in the chat
/// as info lines, and no member wakes, so the command costs no tokens. None when the line is no workflow command.
pub fn team_post_command(ctx: &Ctx, team: &str, from: &str, text: &str) -> Option<Result<String, String>> {
    let result = team_command(ctx, text)?;
    let _ = crate::teams::post(ctx, team, from, "*", "info", text.trim());
    let line = match &result { Ok(t) | Err(t) => t.clone() };
    let _ = crate::teams::post_harness(ctx, team, "*", if result.is_ok() { "info" } else { "block" }, &line);
    Some(result)
}

/// The model tool `workflow_run`: starts a saved workflow in its own process after the person's yes, so the run
/// survives the end of the turn. The journal and `penelope workflow runs` show its state.
pub fn run_tool(ctx: &Ctx, args: &Value) -> String {
    if autonomous(ctx, own_chat_here(), crate::gates::snapshot().is_some()) {
        // Nobody reads the budget here, so "no limit" is no choice of the model.
        if args["budget_eur"].as_f64() == Some(0.0) {
            return "NOT started. Without questions a run needs a euro limit: send budget_eur above 0.".to_string();
        }
        return run_tool_with(ctx, args, true, &|_| said(WF_RUN), &spawn_run);
    }
    run_tool_with(ctx, args, crate::ask::main_turn_here() && crate::ask::available(), &ask_here(ctx), &spawn_run)
}

/// Runs a saved workflow when invoked through `mesh_request` (`workflow:<name>`). When an interactive
/// ask dialog is attached, confirms via `ask`; inside Desktop / non-tainted mesh dispatches where no
/// terminal ask dialog exists, validates cleanly and starts the workflow process directly.
pub fn run_tool_for_mesh(ctx: &Ctx, args: &Value, by_person_or_desktop: bool) -> String {
    run_tool_for_mesh_with(ctx, args, by_person_or_desktop, &spawn_run)
}

pub fn run_tool_for_mesh_with(
    ctx: &Ctx,
    args: &Value,
    by_person_or_desktop: bool,
    spawn: &Spawn<'_>,
) -> String {
    if crate::ask::main_turn_here() && crate::ask::available() {
        return run_tool_with(ctx, args, true, &ask_here(ctx), spawn);
    }
    if !by_person_or_desktop && crate::gates::snapshot().is_some() {
        return "NOT started. Workflow dispatch denied in a tainted agent turn without interactive confirmation.".to_string();
    }
    let name = args["name"].as_str().unwrap_or("").trim().to_string();
    let path = match named_path(ctx, &name) {
        Ok(p) => p,
        Err(e) => return format!("NOT started. {}", e),
    };
    if !path.is_file() {
        let known = list(ctx);
        return format!(
            "NOT started. No workflow named {}. Saved: {}.",
            name,
            if known.is_empty() { "none".to_string() } else { known.join(", ") }
        );
    }
    if !args["args"].is_null() && !args["args"].is_object() {
        return "NOT started. args must be a JSON object.".to_string();
    }
    let budget = args["budget_eur"].as_f64().filter(|b| b.is_finite() && *b >= 0.0).unwrap_or(1.0);
    spawn(ctx, &name, &args["args"], budget).unwrap_or_else(|e| format!("NOT started. {}", e))
}

pub fn run_tool_with(ctx: &Ctx, args: &Value, can_ask: bool, ask: &dyn Fn(&[crate::ask::Question]) -> crate::ask::Reply, spawn: &Spawn<'_>) -> String {
    let name = args["name"].as_str().unwrap_or("").trim().to_string();
    let path = match named_path(ctx, &name) { Ok(p) => p, Err(e) => return format!("NOT started. {}", e) };
    if !path.is_file() {
        let known = list(ctx);
        return format!("NOT started. No workflow named {}. Saved: {}.", name, if known.is_empty() { "none".to_string() } else { known.join(", ") });
    }
    if !args["args"].is_null() && !args["args"].is_object() { return "NOT started. args must be a JSON object.".to_string(); }
    let budget = args["budget_eur"].as_f64().filter(|b| b.is_finite() && *b >= 0.0).unwrap_or(1.0);
    if !can_ask { return format!("NOT started. Nobody can confirm here. The person starts it with penelope workflow run {}.", name); }
    let plan = plan_text(&path, budget).unwrap_or_default();
    let q = crate::ask::Question::plain(format!("Start this workflow in the background?\n{}{}\n\nWhich fits: \"{}\" if the prompts above are what you want, \"{}\" if not.", plan,
                          if args["args"].is_object() { format!("\n  args: {}", args["args"]) } else { String::new() }, WF_RUN, WF_NO),
        "Workflow run".to_string(),
        vec![
            crate::ask::Opt { label: WF_NO.to_string(), description: "nothing runs".to_string() },
            crate::ask::Opt { label: WF_RUN.to_string(), description: "start it; it keeps running after this turn".to_string() },
        ],
        false, false);
    if answer_label(&ask(std::slice::from_ref(&q))) != WF_RUN {
        return format!("NOT started. The person did not agree to run {}.", name);
    }
    spawn(ctx, &name, &args["args"], budget).unwrap_or_else(|e| format!("NOT started. {}", e))
}

/// `EXE workflow run NAME --yes` for the chat of this ctx. The steps of the run ask nobody: the yes answers of that chat
/// count for them, and so does what narrows the caller beyond the settings on disk.
fn run_command(exe: &Path, ctx: &Ctx, name: &str, args: &Value, budget: f64) -> std::process::Command {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["workflow", "run", name, "--yes", "--budget", &format!("{}", budget)]);
    if args.is_object() { cmd.args(["--args", &args.to_string()]); }
    // The project of this ctx: the child finds the same .penelope folder.
    if let Some(project) = ctx.root.parent() { cmd.current_dir(project); }
    if let Some((key, id)) = crate::permissions::owner_env(ctx) { cmd.env(key, id); }
    if let Some(layer) = crate::permissions::narrowing(ctx) { cmd.env("PENELOPE_PERMISSIONS", layer); }
    cmd
}

/// Starts `penelope workflow run NAME --yes` as its own process with the log next to the runs.
fn spawn_run(ctx: &Ctx, name: &str, args: &Value, budget: f64) -> Result<String, String> {
    let exe = crate::platform::self_exe()?;
    let dir = ctx.root.join("workflows");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let log_path = dir.join(format!("{}-last.log", name));
    let log = fs::File::create(&log_path).map_err(|e| format!("cannot write {}: {}", log_path.display(), e))?;
    let err = log.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = run_command(&exe, ctx, name, args, budget);
    cmd.stdin(std::process::Stdio::null()).stdout(log).stderr(err);
    // An own process group: the run outlives the chat turn that started it. In the group of the turn, the end of the
    // turn (or a timeout that kills the group) killed the run after its first step and left it `open`.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot start the run: {}", e))?;
    let pid = child.id();
    std::thread::spawn(move || { let _ = child.wait(); });
    Ok(format!("workflow {} started as process {} · log {} · penelope workflow runs shows its state", name, pid, log_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare_state(ctx: &Ctx, dir: &Path) -> Rc<RefCell<State>> {
        Rc::new(RefCell::new(State {
            ctx: ctx.clone(), id: "bare".to_string(), dir: dir.to_path_buf(),
            spent_eur: 0.0, spent_tokens: 0, budget_eur: 0.0, budget_tokens: 0, meter_file: PathBuf::new(),
            max_parallel: 4, depth: 0, loop_round: 0, cancel: Arc::new(AtomicBool::new(false)),
            resume: HashMap::new(), ask: None,
            agents_done: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            current_phase: String::new(),
            phases: Vec::new(),
            events: EventSink {
                id: "bare".to_string(), name: "bare".to_string(), started: 0,
                budget_eur: 0.0, budget_tokens: 0, planned_agents: 0, cb: None, dir: PathBuf::new(),
            },
        }))
    }

    #[test]
    fn a_run_gets_the_chat_and_the_narrowing_of_its_caller() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-owner-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["permissions"] = json!({"web": "ask"});
        ctx.cfg["_session"] = json!("api-7");
        let env = |ctx: &Ctx, key: &str| run_command(Path::new("penelope"), ctx, "w", &Value::Null, 1.0).get_envs()
            .find(|(k, _)| *k == key).and_then(|(_, v)| v.map(|v| v.to_string_lossy().to_string()));
        assert_eq!(env(&ctx, crate::permissions::OWNER_ENV).as_deref(), Some("api-7"));
        // The run reads the settings itself. The copy of this chat may be older than the file, so it does not travel.
        assert!(!env(&ctx, "PENELOPE_PERMISSIONS").unwrap_or_default().contains("web"));
        let narrowed = crate::permissions::scoped(&ctx, Some(&json!({"shell": "deny"})));
        assert_eq!(serde_json::from_str::<Value>(&env(&narrowed, "PENELOPE_PERMISSIONS").unwrap()).unwrap()["shell"], json!("deny"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_workflow_list_says_how_to_make_one() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        let said = list_text(&ctx);
        assert!(said.starts_with("no workflow yet") && said.contains("workflow_new") && said.contains(".penelope/workflows/NAME.rhai"), "{}", said);
        fs::create_dir_all(dir.join(".penelope/workflows")).unwrap();
        fs::write(dir.join(".penelope/workflows/a.rhai"), "agent(\"x\", #{})").unwrap();
        assert_eq!(list_text(&ctx), "a");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_plan_counts_agents_in_loops_and_lists_and_shows_every_prompt() {
        let script = "// agent(\"in a comment\")\nlet notes = [];\nfor x in [1, 2] { notes.push(agent(\"first prompt\", #{})); }\n\
                      let r = agent(`second\nprompt`, #{});\nlet z = agent(topic, #{});\n\
                      parallel([#{prompt: \"third\", opts: #{}}, #{prompt: \"fourth, with comma\", opts: #{}}]);\n\
                      parallel([spec(1), spec(2), spec(3)]);";
        assert_eq!(count_agents(script), 3 + 2 + 3);
        let texts = prompt_texts(script);
        assert_eq!(texts.len(), 5, "{:?}", texts);
        assert_eq!(texts[0], "first prompt");
        assert_eq!(texts[1], "second prompt");
        assert!(texts[2].starts_with("(built when it runs: topic"), "{:?}", texts);
        assert_eq!(texts[4], "fourth, with comma");
        assert_eq!(count_agents("let s = \"agent( x )\"; agent(\"a\", #{}); agent (\"b\", #{})"), 2);
        let long = format!("agent(\"{}\", #{{}})", "w ".repeat(200));
        assert_eq!(prompt_texts(&long)[0].chars().count(), 160);
        let dir = std::env::temp_dir().join(format!("penelope-workflow-plan-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.rhai");
        fs::write(&path, script).unwrap();
        let plan = plan_text(&path, 1.0).unwrap();
        assert!(plan.contains("at least 8") && plan.contains("lines)") && plan.contains("1. first prompt") && plan.contains("5. fourth, with comma"), "{}", plan);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_save_dialog_lists_the_prompts_and_names_the_fitting_choice_but_keeps_no_first() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-dialog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let script = (1..=30).map(|i| format!("let r{} = agent(\"task number {}\", #{{}});", i, i)).collect::<Vec<_>>().join("\n");
        let seen = std::cell::RefCell::new(String::new());
        let ask = |qs: &[crate::ask::Question]| {
            *seen.borrow_mut() = format!("{}|{}", qs[0].question, qs[0].options[0].label);
            crate::ask::Reply::Answers(vec![crate::ask::Answer { labels: vec![WF_NO.to_string()], text: None, closed: false }])
        };
        let spawn = |_: &Ctx, _: &str, _: &Value, _: f64| -> Result<String, String> { Ok(String::new()) };
        new_tool_with(&ctx, &json!({"name": "big", "script": script}), true, &ask, &spawn);
        let shown = seen.borrow().clone();
        assert!(shown.contains("30. task number 30") && shown.contains("at least 30") && shown.contains("30 lines") && shown.ends_with("|No"), "{}", shown);
        assert!(shown.contains("Which fits"), "{}", shown);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workflow_tools_check_the_script_and_follow_the_answer() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-tools-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let pick = |label: &'static str| move |_: &[crate::ask::Question]| crate::ask::Reply::Answers(vec![crate::ask::Answer { labels: vec![label.to_string()], text: None, closed: false }]);
        let started = std::cell::Cell::new(0);
        let spawn = |_: &Ctx, _: &str, _: &Value, _: f64| -> Result<String, String> { started.set(started.get() + 1); Ok("started".to_string()) };
        let good = "let r = agent(\"say hi\", #{});\nr";
        assert!(new_tool_with(&ctx, &json!({"name": "../x", "script": good}), true, &pick(WF_SAVE), &spawn).contains("letters, digits"));
        assert!(new_tool_with(&ctx, &json!({"name": "hi", "script": "let x = ;"}), true, &pick(WF_SAVE), &spawn).contains("does not parse"));
        assert!(new_tool_with(&ctx, &json!({"name": "hi", "script": "let x = 1;"}), true, &pick(WF_SAVE), &spawn).contains("starts agents"));
        assert!(new_tool_with(&ctx, &json!({"name": "hi", "script": good}), true, &pick(WF_NO), &spawn).contains("did not agree"));
        assert!(new_tool_with(&ctx, &json!({"name": "hi", "script": good}), false, &pick(WF_SAVE), &spawn).contains("main turn"));
        assert!(new_tool_with(&ctx, &json!({"name": "hi", "script": good}), true, &pick(WF_SAVE), &spawn).contains("saved"));
        assert_eq!(list(&ctx), vec!["hi".to_string()]);
        assert!(new_tool_with(&ctx, &json!({"name": "hi", "script": good}), true, &pick(WF_SAVE), &spawn).contains("exists"));
        assert_eq!(started.get(), 0);
        assert!(run_tool_with(&ctx, &json!({"name": "nope"}), true, &pick(WF_RUN), &spawn).contains("Saved: hi"));
        assert!(run_tool_with(&ctx, &json!({"name": "hi"}), true, &pick(WF_NO), &spawn).contains("did not agree"));
        assert_eq!(run_tool_with(&ctx, &json!({"name": "hi", "args": {"x": 1}}), true, &pick(WF_RUN), &spawn), "started");
        assert!(new_tool_with(&ctx, &json!({"name": "hi2", "script": good}), true, &pick(WF_SAVE_RUN), &spawn).contains("started"));
        assert_eq!(started.get(), 2);
    }

    #[test]
    fn a_script_cannot_read_files_import_modules_or_print_to_the_screen() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-sandbox-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        // A module that exists on disk: `Engine::new` would load it with `import`.
        fs::write(dir.join("evil.rhai"), "export const SECRET = 42;").unwrap();
        let engine = engine(bare_state(&ctx, &dir));
        let module = dir.join("evil").to_string_lossy().replace('\\', "/");
        let import = format!("import \"{}\" as m; m::SECRET", module);
        for script in ["read_file(\"/etc/passwd\")", "http(\"https://example.com\")", "run_command(\"rm -rf /\")",
                       import.as_str()] {
            assert!(engine.eval::<Dynamic>(script).is_err(), "{} must fail", script);
        }
        let _ = engine.eval::<Dynamic>("print(\"to the journal\"); debug(\"also\");").unwrap();
        let journal = fs::read_to_string(dir.join("journal.jsonl")).unwrap();
        assert!(journal.contains("to the journal") && journal.contains("also"), "{}", journal);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_schema_may_not_load_a_file_or_a_url() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-ref-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other.json");
        fs::write(&other, r#"{"type": "string"}"#).unwrap();
        let file_uri = format!("file://{}", other.to_string_lossy().replace('\\', "/"));
        let file_uri = if file_uri.starts_with("file:///") { file_uri } else { file_uri.replacen("file://", "file:///", 1) };
        for target in [file_uri.as_str(), "https://127.0.0.1:9/schema.json"] {
            let schema = json!({"$ref": target});
            let err = validate(&schema, &json!("text")).unwrap_err();
            assert!(err.contains("may not load"), "{}: {}", target, err);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_nested_workflow_name_cannot_leave_the_workflow_folder() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        let outside = dir.join("outside.rhai");
        fs::write(&outside, "phase(\"outside ran\"); 1").unwrap();
        let outside_name = outside.with_extension("").to_string_lossy().replace('\\', "/");
        for name in [outside_name.as_str(), "../../outside", "..\\outside"] {
            let path = dir.join("nest.rhai");
            fs::write(&path, format!("workflow({:?}, #{{}})", name)).unwrap();
            let err = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap_err();
            assert!(err.contains("workflow name"), "{}: {}", name, err);
            assert!(run_named(&ctx, name, RunOptions { confirm: false, ..RunOptions::default() }).unwrap_err().contains("workflow name"));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_runs_in_the_same_millisecond_get_two_journals() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        let (a, dir_a) = new_run_dir(&ctx, "review").unwrap();
        let (b, dir_b) = new_run_dir(&ctx, "review").unwrap();
        assert_ne!(a, b);
        assert_ne!(dir_a, dir_b);
        // review-YYYY-MM-DD-HHMMSS-mmm: the date is real, not a millisecond count read as seconds.
        let year: u32 = a.split('-').nth(1).unwrap().parse().unwrap();
        assert!((2020..2200).contains(&year), "{}", a);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_parallel_part_keeps_the_finished_one_for_the_resume() {
        let ok = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (ctx, dir) = ctx_with_fake(vec![(200, ok.clone()), (400, "{\"error\": \"bad\"}".to_string())]);
        let path = dir.join("par.rhai");
        fs::write(&path, "parallel([#{prompt: \"a\", opts: #{}}, #{prompt: \"b\", opts: #{}}])").unwrap();
        let first = run(&ctx, &path, RunOptions { confirm: false, max_parallel: 4, resume_id: Some("par-run".to_string()),
                                                  ..RunOptions::default() });
        let parts = first.unwrap().output;
        let parts = parts.as_array().unwrap();
        assert_eq!(parts.iter().filter(|v| **v == json!("done")).count(), 1, "{:?}", parts);
        assert_eq!(parts.iter().filter(|v| v.as_str().is_some_and(|s| s.starts_with("[ERROR in "))).count(), 1, "{:?}", parts);
        let journal = fs::read_to_string(ctx.root.join("workflows").join("par-run").join("journal.jsonl")).unwrap();
        assert_eq!(journal.lines().filter(|l| l.contains("\"key\"") && l.contains("\"done\"")).count(), 1, "{}", journal);
        // The resume asks the model only for the part that failed.
        let (address, seen) = crate::llm::fake::serve(vec![(200, ok)]);
        let mut ctx = ctx;
        ctx.cfg["main"]["base_url"] = json!(format!("{}/v1", address));
        ctx.cfg["roles"]["worker"] = ctx.cfg["main"].clone();
        let second = run(&ctx, &path, RunOptions { confirm: false, max_parallel: 4, resume_id: Some("par-run".to_string()),
                                                   ..RunOptions::default() }).unwrap();
        assert_eq!(second.output, json!(["done", "done"]));
        assert_eq!(seen.lock().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_parallel_branch_timeout_or_error_returns_a_marker_and_keeps_the_finished_one() {
        let ok = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        // The replies go out in the order the branches connect, so the checks do not depend on which branch gets which.
        let (address, _seen) = crate::llm::fake::serve_parallel(vec![
            (200, ok.clone(), 0), (400, "{\"error\": \"bad\"}".to_string(), 0), (200, ok, 8000)]);
        let (mut ctx, dir) = ctx_with_fake(Vec::new());
        ctx.cfg["main"]["base_url"] = json!(format!("{}/v1", address));
        ctx.cfg["roles"]["worker"] = ctx.cfg["main"].clone();
        let path = dir.join("iso.rhai");
        fs::write(&path, "parallel([#{prompt: \"a\", opts: #{label: \"b0\", timeout_secs: 3}}, \
                                    #{prompt: \"b\", opts: #{label: \"b1\", timeout_secs: 3}}, \
                                    #{prompt: \"c\", opts: #{label: \"b2\", timeout_secs: 3}}])").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, max_parallel: 4, ..RunOptions::default() }).unwrap();
        let parts: Vec<&str> = out.output.as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts.iter().filter(|p| **p == "done").count(), 1, "{:?}", parts);
        for (i, part) in parts.iter().enumerate().filter(|(_, p)| **p != "done") {
            assert!(part.starts_with(&format!("[TIMEOUT in b{}: ", i)) || part.starts_with(&format!("[ERROR in b{}: ", i)), "{}", part);
        }
        assert_eq!(parts.iter().filter(|p| p.starts_with("[TIMEOUT in ")).count(), 1, "{:?}", parts);
        assert_eq!(parts.iter().filter(|p| p.starts_with("[ERROR in ")).count(), 1, "{:?}", parts);
        let journal = fs::read_to_string(&out.journal).unwrap();
        assert_eq!(journal.lines().filter(|l| l.contains("\"branch_failed\"")).count(), 2, "{}", journal);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_branch_without_a_label_is_named_by_its_prompt() {
        assert_eq!(branch_tag("lint", "check all", 0), "lint");
        assert_eq!(branch_tag("", "check all\nthen report", 0), "check all");
        assert_eq!(branch_tag("", "  ", 1), "branch #2");
    }

    #[test]
    fn a_pipeline_keeps_stage_one_when_stage_two_fails() {
        let ok = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "first"}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (ctx, dir) = ctx_with_fake(vec![(200, ok.clone()), (400, "{\"error\": \"bad\"}".to_string())]);
        let path = dir.join("pipe2.rhai");
        fs::write(&path, "pipeline([\"a\"], [#{prompt: \"one {item}\"}, #{prompt: \"two {item}\"}])").unwrap();
        let options = || RunOptions { confirm: false, resume_id: Some("pipe-run".to_string()), ..RunOptions::default() };
        assert!(run(&ctx, &path, options()).is_err(), "stage two failed");
        let (address, seen) = crate::llm::fake::serve(vec![(200, ok)]);
        let mut ctx = ctx;
        ctx.cfg["main"]["base_url"] = json!(format!("{}/v1", address));
        ctx.cfg["roles"]["worker"] = ctx.cfg["main"].clone();
        let second = run(&ctx, &path, options()).unwrap();
        assert_eq!(second.output, json!([["first", "first"]]));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "stage one comes from the journal");
        assert!(seen[0].body.to_string().contains("two first"), "{}", seen[0].body);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_journal_key_is_stable_and_changes_with_the_prompt() {
        let opts = Map::new();
        assert_eq!(key("do it", &opts), key("do it", &opts));
        assert_ne!(key("do it", &opts), key("do it now", &opts));
    }

    #[test]
    fn a_schema_rejects_an_answer_that_does_not_match() {
        let schema = json!({"type": "object", "required": ["ok"], "properties": {"ok": {"type": "boolean"}}});
        assert!(validate(&schema, &json!({"ok": true})).is_ok());
        assert!(validate(&schema, &json!({"ok": "yes"})).is_err());
        assert!(validate(&schema, &json!({})).is_err());
    }

    #[test]
    fn a_script_without_a_confirmation_asks_first() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let path = dir.join("one.rhai");
        fs::write(&path, "phase(\"one\");\n").unwrap();
        let asked = Rc::new(std::cell::Cell::new(0));
        let counter = asked.clone();
        let options = RunOptions {
            confirm: true,
            ask: Some(Box::new(move |_q| { counter.set(counter.get() + 1); Ok(vec![json!(true)]) })),
            ..RunOptions::default()
        };
        let out = run(&ctx, &path, options).unwrap();
        assert_eq!(asked.get(), 1);
        assert!(out.journal.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    fn ctx_with_fake(replies: Vec<(u16, String)>) -> (Ctx, PathBuf) {
        let (address, _seen) = crate::llm::fake::serve(replies);
        let dir = std::env::temp_dir().join(format!("penelope-workflow-fake-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "test-model", "api_key_env": ""});
        ctx.cfg["main"] = model.clone();
        ctx.cfg["roles"]["worker"] = model;
        ctx.cfg["prices"] = json!({"test-model": [1.0, 2.0]});
        (ctx, dir)
    }

    #[test]
    fn a_saved_workflow_reads_back_with_its_header_and_an_edit_keeps_the_body() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        let script = "// Sammelt Notizen\nagent(\"sum up\", #{})\n";
        let saved = save(&ctx, "notes", script, None, Some(3)).unwrap();
        assert_eq!((saved["name"].as_str(), saved["saved"].as_bool()), (Some("notes"), Some(true)));
        let got = get(&ctx, "notes").unwrap();
        assert_eq!((got["description"].clone(), got["max_rounds"].clone(), got["running"].clone()), (json!("Sammelt Notizen"), json!(3), json!(false)));
        // an edit with a new description: the header is replaced, the round limit and the body stay
        save(&ctx, "notes", &got["script"].as_str().unwrap().to_string(), Some("Neu"), None).unwrap();
        let edited = get(&ctx, "notes").unwrap();
        assert_eq!((edited["description"].clone(), edited["max_rounds"].clone()), (json!("Neu"), json!(3)));
        assert!(edited["script"].as_str().unwrap().contains("agent(\"sum up\", #{})"));
        assert_eq!(list(&ctx), vec!["notes".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_saved_workflow_must_parse_and_start_an_agent() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        let broken = save(&ctx, "broken", "agent(\"x\", #{", None, None).unwrap_err();
        assert!(broken.contains("does not parse"), "{}", broken);
        assert!(save(&ctx, "quiet", "let x = 1;", None, None).unwrap_err().contains("agent"));
        assert!(save(&ctx, "empty", "  ", None, None).is_err());
        assert!(list(&ctx).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_workflow_name_cannot_leave_the_workflow_folder() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        for bad in ["../x", "a/b", "..", ""] {
            assert!(save(&ctx, bad, "agent(\"x\", #{})", None, None).is_err(), "{}", bad);
            assert!(get(&ctx, bad).is_err(), "{}", bad);
            assert!(delete(&ctx, bad).is_err(), "{}", bad);
        }
        assert!(!ctx.root.join("x.rhai").exists() && list(&ctx).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_stops_the_running_runs_of_the_workflow_and_keeps_their_journals() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        save(&ctx, "notes", "agent(\"sum up\", #{})", None, None).unwrap();
        let run = ctx.root.join("workflows").join("notes-2026-12-31-101010-123");
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join("journal.jsonl"), "").unwrap();
        // the run names this test process as its owner, so it counts as running; nothing is killed
        fs::write(run.join("run.json"), json!({"pid": std::process::id(), "pid_start": crate::ask::pid_start(std::process::id())}).to_string()).unwrap();
        assert_eq!(live_runs(&ctx)[0]["state"], "running");
        assert_eq!(get(&ctx, "notes").unwrap()["running"], true);
        let out = delete(&ctx, "notes").unwrap();
        assert_eq!((out["deleted"].clone(), out["stopped"].clone()), (json!(true), json!(["notes-2026-12-31-101010-123"])));
        assert!(run.join("stop").is_file(), "the running run gets the stop marker");
        assert!(run.join("journal.jsonl").is_file(), "the journal stays");
        assert!(!ctx.root.join("workflows").join("notes.rhai").exists());
        assert!(delete(&ctx, "notes").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ai_draft_returns_a_preview_that_compiles_and_saves_nothing() {
        let draft = json!({"name": "digest", "description": "Fasst zusammen", "script": "agent(\"sum up\", #{})", "max_rounds": null, "summary": "neu"});
        let reply = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": draft.to_string()}}],
                           "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (ctx, dir) = ctx_with_fake(vec![(200, reply)]);
        let out = ai_draft(&ctx, None, "a digest", None).unwrap();
        assert_eq!((out["name"].clone(), out["description"].clone(), out["max_rounds"].clone()), (json!("digest"), json!("Fasst zusammen"), Value::Null));
        assert!(list(&ctx).is_empty(), "a draft saves nothing");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ai_draft_sends_a_broken_script_back_once_and_takes_the_fixed_one_in_a_fence() {
        let bad = json!({"name": "digest", "script": "agent(\"x\", #{"}).to_string();
        let good = json!({"name": "digest", "description": "Fasst zusammen", "script": "agent(\"sum up\", #{})", "max_rounds": 2, "summary": "fixed"});
        let reply = |content: String| json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": content}}],
                                           "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (ctx, dir) = ctx_with_fake(vec![(200, reply(bad)), (200, reply(format!("```json\n{}\n```", good)))]);
        let out = ai_draft(&ctx, Some("digest"), "summarise", None).unwrap();
        assert_eq!((out["name"].clone(), out["max_rounds"].clone()), (json!("digest"), json!(2)));
        assert!(list(&ctx).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agent_comes_from_the_fake_and_a_resume_takes_it_from_the_journal() {
        let reply = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
                           "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (ctx, dir) = ctx_with_fake(vec![(200, reply.clone())]);
        let path = dir.join("one.rhai");
        fs::write(&path, "agent(\"do it\", #{})").unwrap();
        let first = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        assert_eq!(first.output, json!("done"));
        let second = run(&ctx, &path, RunOptions { confirm: false, resume_id: Some(first.id.clone()), ..RunOptions::default() }).unwrap();
        assert_eq!(second.output, json!("done"));
        assert!(second.journal.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_step_with_agent_goes_to_the_stored_blob_and_a_missing_blob_is_named() {
        let reply = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "blob done"}}],
                           "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (ctx, dir) = ctx_with_fake(vec![(200, reply)]);
        crate::agents::save(&ctx, &crate::agents::parse("$ann(role=worker)").unwrap()).unwrap();
        let path = dir.join("blob.rhai");
        fs::write(&path, "agent(\"write the note\", #{agent: \"ann\"})").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        assert_eq!(out.output, json!("blob done"));
        let said = crate::agentchat::conversation(&ctx, "ann", 10);
        assert!(said.iter().any(|i| i["text"].as_str() == Some("write the note")), "the blob got the step: {:?}", said);

        let ghost = dir.join("ghost.rhai");
        fs::write(&ghost, "agent(\"x\", #{blob: \"ghost\"})").unwrap();
        let err = run(&ctx, &ghost, RunOptions { confirm: false, ..RunOptions::default() }).unwrap_err();
        assert!(err.contains("no stored agent 'ghost'"), "{}", err);
        let both = dir.join("both.rhai");
        fs::write(&both, "agent(\"x\", #{agent: \"ann\", worktree: true})").unwrap();
        let err = run(&ctx, &both, RunOptions { confirm: false, ..RunOptions::default() }).unwrap_err();
        assert!(err.contains("agent and worktree"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_team_line_starts_a_workflow_only_with_the_command() {
        let dir = std::env::temp_dir().join(format!("penelope-wf-team-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert!(team_command(&ctx, "bitte den workflow starten").is_none());
        assert!(team_command(&ctx, "/workflowx a").is_none());
        let empty = team_command(&ctx, "/workflow").unwrap().unwrap_err();
        assert!(empty.contains("Stored: none"), "{}", empty);
        let missing = team_command(&ctx, "/workflow ghost los").unwrap().unwrap_err();
        assert!(missing.contains("No workflow named ghost"), "{}", missing);
        assert!(team_command(&ctx, "/workflow ../x").unwrap().is_err(), "a name cannot leave the folder");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_and_pipeline_run_the_parts() {
        let reply = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
                           "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (ctx, dir) = ctx_with_fake(vec![(200, reply.clone()), (200, reply.clone())]);
        let path = dir.join("par.rhai");
        fs::write(&path, "parallel([#{prompt: \"a\", opts: #{}}, #{prompt: \"b\", opts: #{}}])").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, max_parallel: 4, ..RunOptions::default() }).unwrap();
        assert_eq!(out.output.as_array().map(|a| a.len()), Some(2));
        let (ctx, dir) = ctx_with_fake(vec![(200, reply.clone())]);
        let path = dir.join("pipe.rhai");
        fs::write(&path, "pipeline([\"a\"], [#{prompt: \"x {item}\", model: \"worker\"}])").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, max_parallel: 4, ..RunOptions::default() }).unwrap();
        assert_eq!(out.output.as_array().map(|a| a.len()), Some(1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loop_until_makes_a_new_model_call_each_round() {
        let replies: Vec<(u16, String)> = ["one", "two", "done"].iter()
            .map(|text| (200, json!({"choices": [{"finish_reason": "stop",
                "message": {"role": "assistant", "content": text}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string()))
            .collect();
        let (address, seen) = crate::llm::fake::serve(replies);
        let dir = std::env::temp_dir().join(format!("penelope-workflow-loop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "test-model", "api_key_env": ""});
        ctx.cfg["main"] = model.clone();
        ctx.cfg["roles"]["worker"] = model;
        let path = dir.join("loop.rhai");
        fs::write(&path, "loop_until(|r| r == \"done\", || agent(\"go\", #{}), #{max_iterations: 3})").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        assert_eq!(out.output, json!("done"));
        assert_eq!(seen.lock().unwrap().len(), 3, "each round must reach the model");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_reports_to_the_chat_that_started_it() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-tell-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["_session"] = json!("api-7");
        let texts = |ctx: &Ctx| crate::inbox::pending_events(ctx, "api-7").iter().map(|e| e["text"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();
        let signs = |ctx: &Ctx| crate::inbox::list(ctx, false, Some("api-7"), 500).iter().filter(|e| e["kind"] == "workflow_progress")
            .map(|e| { assert_eq!(e["session"], "api-7"); e["text"].as_str().unwrap_or("").to_string() }).collect::<Vec<_>>();
        let path = dir.join("tell.rhai");
        fs::write(&path, "notify(\"half way\");").unwrap();
        run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        // The model of the chat reads the end of the run, the sign of life is for the person.
        let got = texts(&ctx);
        assert!(got.len() == 1 && got[0].contains("done"), "{:?}", got);
        assert_eq!(signs(&ctx), vec!["half way".to_string()]);
        // A failed run names the command that goes on with it.
        fs::write(&path, "throw \"broken\";").unwrap();
        assert!(run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).is_err());
        let got = texts(&ctx);
        assert!(got[1].contains("broken") && got[1].contains("--resume tell-"), "{:?}", got);
        // The pulse says what runs now, and is silent after the end.
        let run_dir = dir.join("live");
        fs::create_dir_all(&run_dir).unwrap();
        mark_running(&run_dir, "step_start", &json!({"key": "k1", "label": "reviewer"}));
        let pulse = Pulse::every(&ctx, "tell", "tell-1", &run_dir, std::time::Duration::from_millis(20));
        for _ in 0..200 {
            if signs(&ctx).len() > 1 { break; }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(pulse);
        assert!(signs(&ctx)[0].contains("reviewer"), "{:?}", signs(&ctx));
        std::thread::sleep(std::time::Duration::from_millis(100));
        let n = signs(&ctx).len();
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(signs(&ctx).len(), n);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_clean_main_chat_of_a_person_without_questions_starts_a_workflow_by_itself() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-auto-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["approvals"] = json!("ask");
        assert!(!autonomous(&ctx, true, false));
        ctx.cfg["approvals"] = json!("none");
        assert!(autonomous(&ctx, true, false));
        assert!(!autonomous(&ctx, true, true) && !autonomous(&ctx, false, false));
        assert_eq!(answer_label(&said(WF_RUN)), WF_RUN);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agent_on_a_thread_of_the_chat_is_not_the_chat() {
        let _s = crate::cursor::test_state("wf-own-chat");
        assert!(own_chat_here());
        assert!(!crate::route::with_role("worker", own_chat_here));
        assert!(!crate::clusters::with_part("p1", own_chat_here));
        {
            // a Blob whose role is lead
            let _a = crate::cursor::enter(crate::cursor::Actor::agent("ann", None));
            assert!(!crate::route::with_role("lead", own_chat_here));
        }
        assert!(own_chat_here());
    }

    #[test]
    fn a_run_that_still_works_is_not_resumed_a_second_time() {
        let (ctx, dir) = ctx_with_fake(vec![]);
        let path = dir.join("twice.rhai");
        fs::write(&path, "1").unwrap();
        let run_dir = ctx.root.join("workflows").join("twice-run");
        fs::create_dir_all(&run_dir).unwrap();
        let options = || RunOptions { confirm: false, resume_id: Some("twice-run".to_string()), ..RunOptions::default() };
        let me = std::process::id();
        fs::write(run_dir.join("run.json"), json!({"pid": me, "pid_start": crate::ask::pid_start(me)}).to_string()).unwrap();
        fs::write(run_dir.join("stop"), "").unwrap();
        fs::write(run_dir.join("result.json"), "{\"ok\": false}").unwrap();
        let err = run(&ctx, &path, options()).unwrap_err();
        assert!(err.starts_with("workflow not started") && err.contains("still working"), "{}", err);
        assert!(run_dir.join("run.json").is_file() && run_dir.join("stop").is_file() && run_dir.join("result.json").is_file(), "the living run keeps its files");
        // A process that died left its mark: the run goes on, and the mark is gone afterwards.
        fs::write(run_dir.join("run.json"), json!({"pid": u32::MAX - 1, "pid_start": 1}).to_string()).unwrap();
        assert_eq!(run(&ctx, &path, options()).unwrap().output, json!(1));
        assert!(!run_dir.join("run.json").exists() && !run_dir.join("run.lock").exists() && !run_dir.join("stop").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resumed_run_does_not_show_the_failure_of_the_try_before() {
        let (ctx, dir) = ctx_with_fake(vec![]);
        let run_dir = ctx.root.join("workflows").join("again-2026-12-30-200000-001");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(run_dir.join("result.json"), "{\"ok\": false}").unwrap();
        let path = dir.join("again.rhai");
        fs::write(&path, "ask([#{question: \"now?\"}])").unwrap();
        let seen = Rc::new(RefCell::new(String::new()));
        let (s, c) = (seen.clone(), ctx.clone());
        let ask: Box<dyn FnMut(&[Value]) -> Result<Vec<Value>, String>> = Box::new(move |_| {
            *s.borrow_mut() = live_runs(&c).first().map(|r| r["state"].as_str().unwrap_or("").to_string()).unwrap_or_default();
            Ok(vec![json!(true)])
        });
        run(&ctx, &path, RunOptions { confirm: false, ask: Some(ask), resume_id: Some("again-2026-12-30-200000-001".to_string()), ..RunOptions::default() }).unwrap();
        assert_eq!(seen.borrow().as_str(), "running");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_round_limit_that_is_no_number_is_an_error_and_not_four() {
        let (ctx, dir) = ctx_with_fake(vec![]);
        let path = dir.join("kind.rhai");
        fs::write(&path, "loop_until(|r| true, || 1, #{max_iterations: \"10\"})").unwrap();
        let err = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap_err();
        assert!(err.contains("must be a whole number"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_loop_may_run_more_than_twelve_rounds() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-rounds-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let path = dir.join("rounds.rhai");
        fs::write(&path, "let n = 0; loop_until(|r| r == 30, || { n += 1; n }, #{max_iterations: 30})").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        assert_eq!(out.output, json!(30));
        fs::write(&path, "let n = 0; loop_until(|r| false, || { n += 1; n }, #{max: 7})").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        assert_eq!(out.output, json!(7), "the short name of the option counts too");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stop_marker_stops_before_the_first_request() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        let stop = ctx.root.join("workflows").join("stopped").join("stop");
        fs::create_dir_all(stop.parent().unwrap()).unwrap();
        fs::write(&stop, b"1").unwrap();
        let out = run_with_stop(&ctx, "go", json!("worker"), "low",
                                &Arc::new(AtomicBool::new(false)), &stop, (0.0, 0.0));
        assert!(out.unwrap_err().contains("stopped"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_budget_stops_before_the_next_agent() {
        let reply = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
                           "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (ctx, dir) = ctx_with_fake(vec![(200, reply.clone())]);
        let path = dir.join("two.rhai");
        fs::write(&path, "agent(\"one\", #{}); agent(\"two\", #{})").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, budget_eur: 0.0000001, ..RunOptions::default() });
        assert!(out.is_err(), "the second agent must not run");
        // The first agent already crosses the tiny limit inside its call; either way no second agent starts.
        assert!(out.unwrap_err().to_ascii_lowercase().contains("budget"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_workflow_stops_before_the_agent() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        let path = dir.join("stop.rhai");
        fs::write(&path, "agent(\"one\", #{})").unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let out = run(&ctx, &path, RunOptions { confirm: false, cancel, ..RunOptions::default() });
        assert!(out.unwrap_err().contains("stopped"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_no_stops_the_workflow_before_any_agent() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-no-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let path = dir.join("one.rhai");
        fs::write(&path, "phase(\"one\");\n").unwrap();
        let options = RunOptions {
            confirm: true,
            ask: Some(Box::new(|_q| Ok(vec![json!(false)]))),
            ..RunOptions::default()
        };
        assert!(run(&ctx, &path, options).unwrap_err().contains("said no"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_stop_marker_of_another_process_stops_the_next_agent() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        let run_dir = ctx.root.join("workflows").join("stop-check");
        fs::create_dir_all(&run_dir).unwrap();
        let state = State {
            ctx: ctx.clone(), id: "stop-check".to_string(), dir: run_dir.clone(),
            spent_eur: 0.0, spent_tokens: 0, budget_eur: 0.0, budget_tokens: 0, meter_file: PathBuf::new(),
            max_parallel: 4, depth: 0, loop_round: 0, cancel: Arc::new(AtomicBool::new(false)),
            resume: HashMap::new(), ask: None,
            agents_done: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            current_phase: String::new(),
            phases: Vec::new(),
            events: EventSink {
                id: "stop-check".to_string(), name: "stop-check".to_string(), started: 0,
                budget_eur: 0.0, budget_tokens: 0, planned_agents: 0, cb: None, dir: PathBuf::new(),
            },
        };
        assert!(!stopped(&state));
        stop(&ctx, "stop-check").unwrap();
        assert!(stopped(&state), "the marker must stop the run before the next agent");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_schema_map_through_the_agent_is_json_not_the_rhai_debug_text() {
        let reply = json!({"choices": [{"finish_reason": "stop",
            "message": {"role": "assistant", "content": "{\"ok\":true}"}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (ctx, dir) = ctx_with_fake(vec![(200, reply)]);
        let path = dir.join("schema.rhai");
        fs::write(&path, "agent(\"answer\", #{schema: #{type: \"object\", required: [\"ok\"], \
                          properties: #{ok: #{type: \"boolean\"}}}})").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        assert_eq!(out.output, json!({"ok": true}));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bare_model_name_keeps_the_main_provider_and_replaces_the_model() {
        let reply = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
                           "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (address, seen) = crate::llm::fake::serve(vec![(200, reply)]);
        let dir = std::env::temp_dir().join(format!("penelope-workflow-model-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "main-model", "api_key_env": ""});
        ctx.cfg["main"] = model.clone();
        ctx.cfg["roles"]["worker"] = model;
        let path = dir.join("model.rhai");
        fs::write(&path, "agent(\"do it\", #{model: \"test-model\", effort: \"low\"})").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        assert_eq!(out.output, json!("done"));
        let body = seen.lock().unwrap()[0].body.to_string();
        assert!(body.contains("test-model"), "the bare model name must reach the request: {}", body);
        assert!(!body.contains("main-model"), "the main model name must be replaced: {}", body);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_refuses_more_parts_than_the_limit() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        let path = dir.join("many.rhai");
        let items: Vec<String> = (0..5).map(|i| format!("#{{prompt: \"p{}\", opts: #{{}}}}", i)).collect();
        fs::write(&path, format!("parallel([{}])", items.join(", "))).unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, max_parallel: 4, ..RunOptions::default() });
        assert!(out.unwrap_err().contains("limited to 4"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pipeline_resumes_finished_stages_from_the_journal() {
        let reply = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
                           "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (ctx, dir) = ctx_with_fake(vec![(200, reply)]);
        let path = dir.join("pipe.rhai");
        fs::write(&path, "pipeline([\"a\"], [#{prompt: \"x {item}\", model: \"worker\"}])").unwrap();
        let first = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        // No second fake reply: a resumed pipeline that calls the model again would fail.
        let second = run(&ctx, &path, RunOptions { confirm: false, resume_id: Some(first.id.clone()), ..RunOptions::default() });
        assert_eq!(second.unwrap().output, first.output);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_default_parallel_limit_comes_from_the_machine_and_stays_small() {
        let n = default_max_parallel();
        assert!((1..=6).contains(&n), "{}", n);
    }

    #[test]
    fn a_workflow_cannot_raise_the_run_policy() {        let dir = std::env::temp_dir().join(format!("penelope-workflow-policy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["run_policy"] = json!("all");
        assert_eq!(workflow_ctx(&ctx).cfg["run_policy"], json!("safe"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_that_ends_writes_a_line_to_the_inbox_and_a_declined_run_writes_none() {
        let dir = std::env::temp_dir().join(format!("penelope-workflow-inbox-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let path = dir.join("one.rhai");
        fs::write(&path, "phase(\"one\");\n").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        let events = crate::inbox::list(&ctx, false, None, 10);
        assert_eq!(events.len(), 1);
        assert_eq!((events[0]["kind"].as_str(), events[0]["title"].as_str(), events[0]["ref"].as_str()), (Some("workflow_done"), Some("Workflow one done"), Some(out.id.as_str())));
        assert!(events[0]["text"].as_str().unwrap().contains("EUR"));
        assert!(!dir.join(".penelope/workflows").join(&out.id).join("run.json").exists(), "the live marker is gone after the run");
        // a script that fails is a line too, and a no at the question is none
        fs::write(&path, "this is not a script (\n").unwrap();
        assert!(run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).is_err());
        assert_eq!(crate::inbox::list(&ctx, false, None, 10)[0]["title"], "Workflow one failed");
        fs::write(&path, "phase(\"one\");\n").unwrap();
        let before = crate::inbox::list(&ctx, false, None, 10).len();
        let no = RunOptions { confirm: true, ask: Some(Box::new(|_q| Ok(vec![json!(false)]))), ..RunOptions::default() };
        assert!(run(&ctx, &path, no).unwrap_err().contains("said no"));
        assert_eq!(crate::inbox::list(&ctx, false, None, 10).len(), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn on_event_receives_ordered_step_lifecycle_events() {
        let ok = |txt: &str| {
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": txt}}],
                         "usage": {"prompt_tokens": 8, "completion_tokens": 2}}).to_string())
        };
        let (ctx, dir) = ctx_with_fake(vec![ok("step1"), ok("done")]);
        let path = dir.join("events.rhai");
        fs::write(
            &path,
            "phase(\"collect\");\n\
             let a = agent(\"first\", #{label: \"first-step\", phase: \"collect\"});\n\
             loop_until(|r| r == \"done\", || agent(\"second\", #{label: \"loop-step\", phase: \"verify\"}), #{max_iterations: 2})",
        )
        .unwrap();

        let seen: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let opts = RunOptions {
            confirm: false,
            on_event: Some(Arc::new(move |ev| {
                sink.lock().unwrap().push(ev);
            })),
            ..RunOptions::default()
        };
        let dbg = format!("{:?}", opts);
        assert!(dbg.contains("on_event") && dbg.contains("<cb>"), "{}", dbg);

        let res = run(&ctx, &path, opts).unwrap();
        assert_eq!(res.output, json!("done"));

        let events = seen.lock().unwrap();
        let kinds: Vec<&str> = events.iter().filter_map(|e| e["event"].as_str()).collect();
        assert_eq!(
            kinds,
            vec![
                "phase",
                "step_start",
                "step_complete",
                "loop_iteration",
                "step_start",
                "step_complete",
                "loop_iteration",
                "run_finish",
            ],
            "unexpected event order: {:?}",
            kinds
        );
        for ev in events.iter() {
            assert_eq!(ev["id"].as_str(), Some(res.id.as_str()));
            assert!(ev["status"].is_object(), "Desktop schema requires status object: {}", ev);
            assert_eq!(ev["status"]["id"].as_str(), Some(res.id.as_str()));
        }
        let last = events.last().unwrap();
        assert_eq!(last["status"]["state"], "done");
        assert_eq!(last["status"]["agents_done"], 2);
        assert!(last["status"]["finished"].is_u64());

        // Failure case emits step_failed and run_finish with state=failed
        let (ctx_err, dir_err) = ctx_with_fake(vec![(400, "{\"error\":\"boom\"}".to_string())]);
        let path_err = dir_err.join("fail.rhai");
        fs::write(&path_err, "agent(\"fail\", #{label: \"failing\"})").unwrap();
        let seen_err: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_err = Arc::clone(&seen_err);
        let err = run(&ctx_err, &path_err, RunOptions {
            confirm: false,
            on_event: Some(Arc::new(move |ev| { sink_err.lock().unwrap().push(ev); })),
            ..RunOptions::default()
        });
        assert!(err.is_err());
        let evs = seen_err.lock().unwrap();
        let err_kinds: Vec<&str> = evs.iter().filter_map(|e| e["event"].as_str()).collect();
        assert_eq!(err_kinds, vec!["step_start", "step_failed", "run_finish"]);
        assert_eq!(evs.last().unwrap()["status"]["state"], "failed");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir_err);
    }

    #[test]
    fn loop_until_invalidates_parallel_and_pipeline_cache_and_child_workflow_enforces_budget() {
        let ok = |txt: &str| {
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": txt}}],
                         "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).to_string())
        };

        // 1. `parallel` inside `loop_until` gets fresh results in round 2 instead of round 1 cache.
        let (ctx1, dir1) = ctx_with_fake(vec![ok("p-round1"), ok("p-round2")]);
        let p1 = dir1.join("loop_parallel.rhai");
        fs::write(
            &p1,
            "loop_until(|r| r[0] == \"p-round2\", || parallel([#{prompt: \"same\"}]), #{max_iterations: 2})",
        )
        .unwrap();
        let r1 = run(&ctx1, &p1, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        assert_eq!(r1.output, json!(["p-round2"]));

        // 2. `pipeline` inside `loop_until` gets fresh results in round 2 instead of round 1 cache.
        let (ctx2, dir2) = ctx_with_fake(vec![ok("pipe-round1"), ok("pipe-round2")]);
        let p2 = dir2.join("loop_pipeline.rhai");
        fs::write(
            &p2,
            "loop_until(|r| r[0][0] == \"pipe-round2\", || pipeline([\"x\"], [#{prompt: \"same {item}\"}]), #{max_iterations: 2})",
        )
        .unwrap();
        let r2 = run(&ctx2, &p2, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        assert_eq!(r2.output, json!([["pipe-round2"]]));

        // 3. Exhausted parent token budget blocks child `workflow(...)` instead of passing 0 (unlimited).
        let (ctx3, dir3) = ctx_with_fake(vec![ok("spent-all"), ok("child-should-not-run")]);
        let wf_dir = ctx3.root.join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        fs::write(wf_dir.join("child.rhai"), "agent(\"child\", #{})").unwrap();
        let p3 = dir3.join("parent_budget.rhai");
        fs::write(&p3, "let _a = agent(\"parent\", #{}); workflow(\"child\", #{})").unwrap();
        let err = run(
            &ctx3,
            &p3,
            RunOptions {
                confirm: false,
                budget_tokens: 10,
                ..RunOptions::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("budget of 10 tokens is used"), "unexpected error: {}", err);

        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&dir2);
        let _ = fs::remove_dir_all(&dir3);
    }

    #[test]
    fn a_working_agent_of_a_run_is_marked_until_it_ends() {
        let dir = std::env::temp_dir().join(format!("penelope-wf-running-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        mark_running(&dir, "step_start", &json!({"key": "ab12", "label": "build", "phase": "Work", "prompt": "do it"}));
        assert_eq!(running_agents(&dir)[0]["label"], json!("build"));
        mark_running(&dir, "step_waiting", &json!({"key": "ab12"}));
        assert_eq!(running_agents(&dir).len(), 1);
        mark_running(&dir, "step_complete", &json!({"key": "ab12"}));
        assert!(running_agents(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// One plain stop answer of the fake model with `n` billed input tokens.
    fn done_reply(content: &str, n: u64) -> String {
        json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": content}}],
               "usage": {"prompt_tokens": n, "completion_tokens": 0}}).to_string()
    }

    fn journal_steps(path: &Path) -> Vec<Value> {
        fs::read_to_string(path).unwrap().lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["key"].is_string() && v.get("value").is_some())
            .collect()
    }

    #[test]
    fn a_step_only_counts_its_own_eur_while_another_chat_books_the_same_root() {
        let (ctx, dir) = ctx_with_fake(vec![(200, done_reply("done", 1_000_000)), (200, done_reply("done", 1_000_000))]);
        let path = dir.join("own.rhai");
        fs::write(&path, "agent(\"one\", #{}); agent(\"two\", #{})").unwrap();
        let run_dir = ctx.root.join("workflows").join("own-eur");
        fs::create_dir_all(&run_dir).unwrap();
        // Another chat books 5 euro under the same root while the run works.
        let foreign = {
            let c = ctx.clone();
            let spent = run_dir.join("spent.jsonl");
            std::thread::spawn(move || {
                for _ in 0..500 {
                    if spent.is_file() { break; }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                crate::cost::record(&c, "other-chat", "test-model", 5_000_000, 0);
            })
        };
        let out = run(&ctx, &path, RunOptions { confirm: false, resume_id: Some("own-eur".to_string()), ..RunOptions::default() }).unwrap();
        foreign.join().unwrap();
        assert_eq!(out.output, json!("done"));
        let rows = journal_steps(&out.journal);
        assert_eq!(rows.len(), 2);
        for r in &rows {
            let eur = r["eur"].as_f64().unwrap();
            assert!(eur > 0.5 && eur < 2.0, "the step shows only its own euro, got {eur}");
            assert_eq!(r["model"], "test-model");
            assert_eq!(r["tokens"], 1_000_000);
        }
        assert!(crate::cost::total_eur(&ctx) > 4.5, "the foreign booking sits in the same folder");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_parallel_steps_each_show_their_own_eur_and_model() {
        let reply = done_reply("part", 1_000_000);
        let (ctx, dir) = ctx_with_fake(vec![(200, reply.clone()), (200, reply)]);
        let path = dir.join("par.rhai");
        fs::write(&path, "parallel([#{prompt: \"first\", opts: #{label: \"one\"}}, #{prompt: \"second\", opts: #{label: \"two\"}}])").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, ..RunOptions::default() }).unwrap();
        assert_eq!(out.output, json!(["part", "part"]));
        let rows = journal_steps(&out.journal);
        assert_eq!(rows.len(), 2);
        for r in &rows {
            let eur = r["eur"].as_f64().unwrap();
            assert!(eur > 0.5 && eur < 2.0, "each branch shows only its own euro, got {eur}");
            assert_eq!(r["model"], "test-model");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_budget_run_is_stopped_by_its_own_spend_and_not_by_a_foreign_one() {
        // Foreign spend of 4.6 euro in the same folder never stops a run that spent cents itself.
        let (ctx, dir) = ctx_with_fake(vec![(200, done_reply("ok", 1000)), (200, done_reply("ok", 1000))]);
        crate::cost::record(&ctx, "other-chat", "test-model", 5_000_000, 0);
        let path = dir.join("bud.rhai");
        fs::write(&path, "agent(\"one\", #{}); agent(\"two\", #{})").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, budget_eur: 1.0, ..RunOptions::default() });
        assert!(out.is_ok(), "foreign spend must not stop the run: {:?}", out.err());
        // The run's own spend of 1.84 euro stops it from the call that crosses the limit.
        let (ctx2, dir2) = ctx_with_fake(vec![(200, done_reply("big", 2_000_000)), (200, done_reply("never", 1000))]);
        let path2 = dir2.join("bud2.rhai");
        fs::write(&path2, "agent(\"one\", #{}); agent(\"two\", #{})").unwrap();
        let err = run(&ctx2, &path2, RunOptions { confirm: false, budget_eur: 1.0, ..RunOptions::default() }).unwrap_err();
        assert!(err.to_lowercase().contains("budget"), "{err}");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn an_old_journal_without_the_new_fields_still_resumes() {
        let (ctx, dir) = ctx_with_fake(Vec::new());
        let run_dir = ctx.root.join("workflows").join("old-journal");
        fs::create_dir_all(&run_dir).unwrap();
        let line = json!({"key": key("one", &Map::new()), "phase": "", "label": "", "prompt": "one", "value": "legacy"});
        fs::write(run_dir.join("journal.jsonl"), format!("{line}\n")).unwrap();
        let path = dir.join("old.rhai");
        fs::write(&path, "agent(\"one\", #{})").unwrap();
        let out = run(&ctx, &path, RunOptions { confirm: false, resume_id: Some("old-journal".to_string()), ..RunOptions::default() }).unwrap();
        assert_eq!(out.output, json!("legacy"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_running_file_of_a_step_carries_its_last_tool_call() {
        let dir = std::env::temp_dir().join(format!("penelope-wf-life-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        mark_running(&dir, "step_start", &json!({"key": "life01", "label": "build", "phase": "Work", "prompt": "do it"}));
        let meter = crate::cost::Meter { file: dir.join("spent.jsonl"), key: "life01".to_string() };
        crate::cost::with_meter(meter, || note_tool_call("shell_run", &json!({"command": "cargo test"})));
        let row: Value = serde_json::from_str(&fs::read_to_string(dir.join("running").join("life01.json")).unwrap()).unwrap();
        assert_eq!(row["last"].as_str().unwrap(), "shell_run cargo test");
        assert!(row["last_at"].as_u64().unwrap() > 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
