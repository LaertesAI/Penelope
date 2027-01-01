//! Tasks of a Blob with a trigger, the runs they start and the report each run leaves in the Blob's chat.
//!
//! `agents/NAME/tasks.json` holds the tasks, `agents/NAME/tasks-state.json` the last run of each. Both sit in the folder
//! that no file tool and no command of a model may write. A task has one of three kinds: `schedule` (a prompt every N
//! minutes or daily at a time), `commits` (a prompt when a watched repository has new commits) and `guardian`
//! (`guardian.rs`). Nothing here has a timer of its own: the open window or the instance of a persistent Blob calls
//! `tick`. A run that was missed while neither ran is caught up once.
//!
//! The report is built from the events of the turn. It costs no model call.

use crate::agentchat::{agent_dir, utc_day_from_epoch};
use crate::config::Ctx;
use crate::i18n::{pick, Lang};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// The check interval of a `commits` or `guardian` task that names none.
pub const DEFAULT_CHECK: &str = "20m";
const MAX_TASKS: usize = 20;
const MAX_REPOS: usize = 20;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Task {
    pub id: String,
    /// `schedule`, `commits`, `guardian` or `guard` (`guardteam.rs`).
    pub kind: String,
    pub every: Option<String>,
    pub at: Option<String>,
    /// `owner/name` on GitHub, or the path of a local repository.
    pub repos: Vec<String>,
    /// What the Blob does. For `guardian` these are extra review rules of the person.
    pub prompt: String,
    pub enabled: bool,
    pub created: u64,
    pub telegram: bool,
    /// A file with `TELEGRAM_BOT_TOKEN` and `TELEGRAM_HOME_CHANNEL`, used when no chat is paired with Penelope's bot.
    pub telegram_env: String,
    pub max_commits: usize,
    /// The test command of the guardian; empty finds cargo, npm or pytest.
    pub test_cmd: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskState {
    pub last_run: u64,
    /// Last reviewed commit per repository.
    pub heads: HashMap<String, String>,
    /// The error of the last run: the same one again is counted, not reported twice.
    pub error: String,
}

pub struct Exit {
    pub code: i32,
    pub out: String,
    pub err: String,
}

/// One program to run: the test double of a `Host` sees these fields.
pub struct Cmd<'a> {
    pub program: &'a str,
    pub args: Vec<String>,
    pub cwd: Option<&'a Path>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
}

impl<'a> Cmd<'a> {
    pub fn new(program: &'a str, args: &[&str]) -> Cmd<'a> {
        Cmd { program, args: args.iter().map(|s| s.to_string()).collect(), cwd: None, env: Vec::new(), timeout: Duration::from_secs(120) }
    }
    pub fn at(mut self, dir: &'a Path) -> Cmd<'a> {
        self.cwd = Some(dir);
        self
    }
    pub fn within(mut self, t: Duration) -> Cmd<'a> {
        self.timeout = t;
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct Step {
    pub text: String,
    pub ok: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TurnOut {
    pub text: String,
    pub steps: Vec<Step>,
    pub eur: f64,
}

/// One turn of the Blob for a task.
pub struct TurnAsk<'a> {
    pub name: &'a str,
    pub prompt: &'a str,
    /// The folder the turn works in, when it is not the Blob's own.
    pub workspace: Option<&'a Path>,
    /// Names where outside text in the prompt comes from; the turn is then tainted.
    pub outside: Option<&'a str>,
}

/// Everything a task does outside this process: a model turn, a program, a Telegram message.
pub trait Host: Send + Sync {
    fn turn(&self, ctx: &Ctx, ask: &TurnAsk, cancel: &AtomicBool) -> Result<TurnOut, String>;
    fn exec(&self, cmd: &Cmd) -> Result<Exit, String>;
    fn telegram(&self, ctx: &Ctx, task: &Task, text: &str) -> Result<(), String>;
    /// One question to a small model without tools: the answer and the tokens in and out.
    fn ask(&self, _ctx: &Ctx, model: &Value, system: &str, user: &str) -> Result<(String, u64, u64), String> {
        crate::weak::ask_usage_with_timeout(model, system, user, 90, None).map(|(text, used)| (text, used.tokens_in, used.tokens_out))
    }
}

/// The real host: the Blob's own turn, child processes, the Telegram bot.
pub struct RealHost;

impl Host for RealHost {
    fn turn(&self, ctx: &Ctx, ask: &TurnAsk, cancel: &AtomicBool) -> Result<TurnOut, String> {
        let mut c = ctx.clone();
        c.cfg["_task_log"] = json!(false);
        c.cfg["_task_ask"] = json!(true);
        c.cfg["_ask_person"] = json!(true);
        if let Some(dir) = ask.workspace {
            c.cfg["_task_workspace"] = json!(dir.display().to_string());
            c.cfg["edit_policy"] = json!("all");
        }
        let mut steps: Vec<Step> = Vec::new();
        let mut open: HashMap<String, String> = HashMap::new();
        let report = crate::governor::agent(ctx, ask.name, &|| cancel.load(Ordering::SeqCst), &mut |_| {}, || {
            crate::agentchat::run_task_turn(&c, ask.name, ask.prompt, ask.outside, cancel, &mut |ev| match ev {
                crate::backend::Event::ToolStart { id, name, detail } => {
                    open.insert(id, format!("{} {}", name, detail.chars().take(120).collect::<String>()));
                }
                crate::backend::Event::ToolEnd { id, ok, .. } => {
                    if let Some(text) = open.remove(&id) {
                        steps.push(Step { text, ok });
                    }
                }
                _ => {}
            })
        })??;
        Ok(TurnOut { text: report.text, steps, eur: report.eur })
    }

    fn exec(&self, cmd: &Cmd) -> Result<Exit, String> {
        run_program(cmd)
    }

    fn telegram(&self, ctx: &Ctx, task: &Task, text: &str) -> Result<(), String> {
        if crate::bots::notify_paired(ctx, text)? > 0 {
            return Ok(());
        }
        send_from_env_file(ctx, &task.telegram_env, text)
    }
}

/// The Penelope folder of everything a review starts. The tests of a watched repository may be Penelope's own, and
/// without this they would write sessions and settings into the folder of the person.
pub fn review_home() -> PathBuf {
    crate::platform::tmp_dir().join("review-home")
}

/// Runs a program with a time limit; the whole process tree ends at the limit.
pub fn run_program(cmd: &Cmd) -> Result<Exit, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut c = Command::new(cmd.program);
    c.args(&cmd.args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(d) = cmd.cwd {
        c.current_dir(d);
    }
    for (k, v) in &cmd.env {
        c.env(k, v);
    }
    let mut child = c.spawn().map_err(|e| format!("cannot start {}: {}", cmd.program, e))?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let out = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let until = std::time::Instant::now() + cmd.timeout;
    let code = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.code().unwrap_or(-1),
            Ok(None) if std::time::Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                crate::platform::kill_tree(child.id() as u64);
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} did not end within {} s", cmd.program, cmd.timeout.as_secs()));
            }
        }
    };
    Ok(Exit { code, out: out.join().unwrap_or_default(), err: err.join().unwrap_or_default() })
}

/// Sends with the two keys of a `.env` file, as the old guardian script did. Only those two keys are read.
fn send_from_env_file(ctx: &Ctx, file: &str, text: &str) -> Result<(), String> {
    let file = if let Some(rest) = file.trim().strip_prefix("~/") { crate::platform::home().join(rest) } else { PathBuf::from(file.trim()) };
    let body = fs::read_to_string(&file).map_err(|_| "no chat is paired with the Telegram bot and no token file is set".to_string())?;
    let value = |key: &str| {
        body.lines().rev().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string()).filter(|v| !v.is_empty())
    };
    let (Some(token), Some(chat)) = (value("TELEGRAM_BOT_TOKEN"), value("TELEGRAM_HOME_CHANNEL")) else {
        return Err("the token file has no TELEGRAM_BOT_TOKEN and TELEGRAM_HOME_CHANNEL".to_string());
    };
    use crate::bots::Transport;
    crate::bots::Telegram::new(ctx, token.clone()).send(&chat, text, &[]).map(|_| ()).map_err(|e| crate::bots::redact(&e, &[token]))
}

// ---------------------------------------------------------------------------------------------------------------------
// The stored tasks
// ---------------------------------------------------------------------------------------------------------------------

fn tasks_path(ctx: &Ctx, name: &str) -> PathBuf {
    agent_dir(ctx, name).join("tasks.json")
}

fn state_path(ctx: &Ctx, name: &str) -> PathBuf {
    agent_dir(ctx, name).join("tasks-state.json")
}

pub fn list(ctx: &Ctx, name: &str) -> Vec<Task> {
    fs::read_to_string(tasks_path(ctx, name)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn state(ctx: &Ctx, name: &str) -> HashMap<String, TaskState> {
    fs::read_to_string(state_path(ctx, name)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    crate::fslock::write_atomic(path, body.as_bytes()).map_err(|e| format!("cannot write {}: {}", path.display(), e))
}

fn store_state(ctx: &Ctx, name: &str, id: &str, s: &TaskState) {
    let Ok(_lock) = crate::fslock::Lock::take(&agent_dir(ctx, name), "tasks-state.take") else { return };
    let Ok(mut all) = crate::fslock::read_stored::<HashMap<String, TaskState>>(&state_path(ctx, name)) else { return };
    all.insert(id.to_string(), s.clone());
    let _ = write_json(&state_path(ctx, name), &all);
}

fn valid_repo(r: &str) -> bool {
    if r.starts_with('/') || r.starts_with("~/") || (r.len() > 2 && r.as_bytes()[1] == b':') {
        return true;
    }
    let part = |p: &str| !p.is_empty() && !p.starts_with(['-', '.']) && p.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    r.split_once('/').is_some_and(|(o, n)| part(o) && part(n))
}

/// Checks and stores a task. Only the person calls this (window or terminal); no model tool reaches it.
pub fn save(ctx: &Ctx, name: &str, mut task: Task, now: u64) -> Result<Task, String> {
    if crate::agents::entry(ctx, name).is_none() {
        return Err(format!("no stored agent '{}'", name));
    }
    if !matches!(task.kind.as_str(), "schedule" | "commits" | "guardian" | "guard") {
        return Err("A task is schedule, commits, guardian or guard.".to_string());
    }
    task.every = task.every.filter(|s| !s.trim().is_empty());
    task.at = task.at.filter(|s| !s.trim().is_empty());
    task.repos = task.repos.iter().map(|r| r.trim().trim_end_matches('/').to_string()).filter(|r| !r.is_empty()).collect();
    task.prompt = task.prompt.trim().chars().take(8000).collect();
    if task.every.is_some() && task.at.is_some() {
        return Err("Give an interval or a time of day, not both.".to_string());
    }
    if task.kind == "schedule" {
        if task.every.is_none() && task.at.is_none() {
            return Err("A schedule needs an interval (20m, 3h) or a time of day (09:30).".to_string());
        }
        if task.prompt.is_empty() {
            return Err("A schedule needs the task in words.".to_string());
        }
    } else {
        if task.repos.is_empty() || task.repos.len() > MAX_REPOS {
            return Err(format!("Name 1 to {} repositories.", MAX_REPOS));
        }
        if let Some(bad) = task.repos.iter().find(|r| !valid_repo(r)) {
            return Err(format!("A repository is owner/name or a path, not '{}'.", bad));
        }
        if task.at.is_none() && task.every.is_none() {
            task.every = Some(DEFAULT_CHECK.to_string());
        }
    }
    if let Some(e) = &task.every {
        task.every = Some(crate::factories::normalize_every(e)?);
    }
    if let Some(a) = &task.at {
        task.at = Some(crate::factories::normalize_at(a)?);
    }
    task.max_commits = if task.max_commits == 0 { 20 } else { task.max_commits.min(50) };
    let _lock = crate::fslock::Lock::take(&agent_dir(ctx, name), "tasks.take");
    let mut all: Vec<Task> = crate::fslock::read_stored(&tasks_path(ctx, name))?;
    if task.id.is_empty() {
        if all.len() >= MAX_TASKS {
            return Err(format!("A Blob has at most {} tasks.", MAX_TASKS));
        }
        task.id = (1..).map(|n| format!("t{}", n)).find(|id| !all.iter().any(|t| &t.id == id)).unwrap_or_default();
        task.enabled = true;
        task.created = now;
    } else if let Some(old) = all.iter().find(|t| t.id == task.id) {
        task.created = old.created;
    } else {
        return Err(format!("no task '{}'", task.id));
    }
    match all.iter_mut().find(|t| t.id == task.id) {
        Some(t) => *t = task.clone(),
        None => all.push(task.clone()),
    }
    write_json(&tasks_path(ctx, name), &all)?;
    Ok(task)
}

pub fn remove(ctx: &Ctx, name: &str, id: &str) -> Result<(), String> {
    let _lock = crate::fslock::Lock::take(&agent_dir(ctx, name), "tasks.take");
    let mut all: Vec<Task> = crate::fslock::read_stored(&tasks_path(ctx, name))?;
    let before = all.len();
    all.retain(|t| t.id != id);
    if all.len() == before {
        return Err(format!("no task '{}'", id));
    }
    write_json(&tasks_path(ctx, name), &all)
}

/// Whether the task is due at `now`. A schedule counts from its last run (or its creation), a repository check runs at
/// once the first time. However many times were missed, one run makes it up.
pub fn due(task: &Task, s: &TaskState, now: u64, offset: i64) -> bool {
    if !task.enabled {
        return false;
    }
    let base = if s.last_run > 0 { s.last_run } else if task.kind == "schedule" { task.created } else { 0 };
    if let Some(every) = &task.every {
        return crate::factories::every_seconds(every).is_ok_and(|secs| base == 0 || now >= base + secs);
    }
    let Some((h, m)) = task.at.as_deref().and_then(|a| a.split_once(':')) else { return false };
    let Ok(cron) = crate::cron::parse(&format!("{} {} * * *", m.trim_start_matches('0').parse::<u32>().unwrap_or(0), h.parse::<u32>().unwrap_or(0))) else { return false };
    let local = |t: u64| (t as i64 + offset).max(0) as u64;
    base == 0 || cron.next_after(local(base)).is_some_and(|next| next <= local(now))
}

// ---------------------------------------------------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------------------------------------------------

/// What one run did.
#[derive(Debug, Default)]
pub struct Outcome {
    /// What started it, with the commits.
    pub trigger: String,
    pub steps: Vec<Step>,
    pub result: String,
    pub eur: f64,
    pub prs: Vec<String>,
    /// Nothing was to do: counted in one line per day.
    pub quiet: bool,
    pub error: Option<String>,
    /// The same error as the run before: counted in the quiet line.
    pub repeat: bool,
    /// The guard team found a break or a weakened guard: only then it sends a message outside the window.
    pub alarm: bool,
    /// Fix tasks of the findings (`{title, prompt}`): the window offers them, nothing starts by itself.
    pub fixes: Vec<Value>,
}

/// The cause of an error in one sentence, and the setting of the Blob it belongs to.
pub fn explain(lang: Lang, error: &str) -> (String, &'static str) {
    let low = error.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    let say = |en: &str, de: &str, es: &str| pick(lang, en, de, es).to_string();
    let (text, setting) = if has(&["daily limit"]) {
        (say("The daily limit of the persistent Blob is used up.", "Das Tageslimit des dauerhaften Blobs ist aufgebraucht.", "Se agotó el límite diario del Blob permanente."), "limit")
    } else if has(&["budget"]) {
        (say("The budget of the Blob is used up.", "Das Budget des Blobs ist aufgebraucht.", "Se agotó el presupuesto del Blob."), "budget")
    } else if has(&["no model", "api key", "401", "unauthorized", "model is not", "unknown model"]) {
        (say("The model did not answer: check model and key.", "Das Modell hat nicht geantwortet: Modell und Schlüssel prüfen.", "El modelo no respondió: revisa el modelo y la clave."), "model")
    } else if has(&["repository", "repo ", "gh ", "cannot start gh", "clone", "fetch", "could not resolve", "http 404", "not found"]) {
        (say("A repository could not be read.", "Ein Repository ließ sich nicht lesen.", "No se pudo leer un repositorio."), "repos")
    } else if has(&["telegram"]) {
        (say("The Telegram message did not go out.", "Die Telegram-Nachricht ging nicht raus.", "El mensaje de Telegram no salió."), "telegram")
    } else if has(&["xvfb", "virtual desktop", "display"]) {
        (say("The virtual desktop did not start.", "Der virtuelle Desktop startete nicht.", "El escritorio virtual no arrancó."), "desktop")
    } else if has(&["not run.", "not called", "dry run", "refused", "denied", "permission"]) {
        (say("A permission refused a step.", "Eine Freigabe hat einen Schritt verweigert.", "Un permiso rechazó un paso."), "access")
    } else {
        (say("The run failed.", "Der Lauf ist fehlgeschlagen.", "La ejecución falló."), "rules")
    };
    (format!("{} ({})", text, crate::privacy::mask(&error.chars().take(200).collect::<String>()).0), setting)
}

/// Writes the report into the chat of the Blob. A quiet run updates the one line of its day instead of adding one.
pub fn write_report(ctx: &Ctx, name: &str, task: &Task, o: &Outcome, now: u64, secs: u64) -> Value {
    let lang = crate::i18n::of(&ctx.cfg);
    let mask = |t: &str| crate::privacy::mask(t).0;
    let mut item = json!({"role": "report", "t": now, "task": task.id, "trigger": mask(&o.trigger), "text": mask(&o.result), "secs": secs, "eur": o.eur,
                          "steps": o.steps.iter().take(80).map(|s| json!({"text": mask(&s.text.chars().take(260).collect::<String>()), "ok": s.ok})).collect::<Vec<_>>()});
    if !o.prs.is_empty() {
        item["prs"] = json!(o.prs);
    }
    if !o.fixes.is_empty() {
        item["fixes"] = json!(o.fixes);
    }
    if o.alarm {
        item["alarm"] = json!(true);
    }
    if let Some(e) = &o.error {
        let (cause, setting) = explain(lang, e);
        item["error"] = json!({"cause": cause, "setting": setting});
        item["text"] = json!(cause);
    }
    let dir = agent_dir(ctx, name);
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("conversation.jsonl");
    let _lock = crate::fslock::Lock::take(&dir, "conversation.take");
    if o.quiet {
        let day = utc_day_from_epoch(now);
        let text = fs::read_to_string(&path).unwrap_or_default();
        let mut count = 1;
        let mut kept: Vec<&str> = Vec::new();
        for line in text.lines() {
            let v: Value = serde_json::from_str(line).unwrap_or(Value::Null);
            if v["quiet"] == true && utc_day_from_epoch(v["t"].as_u64().unwrap_or(0)) == day {
                count += v["count"].as_u64().unwrap_or(1);
            } else {
                kept.push(line);
            }
        }
        item["quiet"] = json!(true);
        item["count"] = json!(count);
        item["text"] = json!(if o.repeat {
            pick(lang, format!("Same error as before ({} checks today).", count), format!("Unverändert derselbe Fehler ({} Prüfungen heute).", count),
                 format!("El mismo error que antes ({} comprobaciones hoy).", count))
        } else {
            pick(lang, format!("Nothing to do ({} checks today).", count), format!("Nichts zu tun ({} Prüfungen heute).", count),
                 format!("Nada que hacer ({} comprobaciones hoy).", count))
        });
        let mut body: String = kept.iter().map(|l| format!("{}\n", l)).collect();
        body.push_str(&format!("{}\n", item));
        let _ = crate::fslock::write_atomic(&path, body.as_bytes());
    } else {
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{}", item);
        }
    }
    item
}

// ---------------------------------------------------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------------------------------------------------

/// By the folder of the Blob: two open projects may each have one with the same name.
fn running() -> &'static Mutex<HashMap<PathBuf, Arc<AtomicBool>>> {
    static R: OnceLock<Mutex<HashMap<PathBuf, Arc<AtomicBool>>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// Stops the task run of this Blob in this process. False when none runs.
pub fn stop(ctx: &Ctx, name: &str) -> bool {
    match running().lock().unwrap_or_else(|e| e.into_inner()).get(&agent_dir(ctx, name)) {
        Some(c) => {
            c.store(true, Ordering::SeqCst);
            true
        }
        None => false,
    }
}

/// Runs one task now and writes its report. None when another run of this Blob's tasks holds the lock or the Blob
/// works on a message: the task stays due.
pub fn run(host: &dyn Host, ctx: &Ctx, name: &str, id: &str, now: u64, cancel: Arc<AtomicBool>) -> Option<Value> {
    let task = list(ctx, name).into_iter().find(|t| t.id == id)?;
    if crate::agentchat::is_busy(ctx, name) {
        return None;
    }
    let _claim = crate::agentchat::claim_file(&agent_dir(ctx, name), "tasks.lock").ok().flatten()?;
    let mut s = state(ctx, name).remove(id).unwrap_or_default();
    s.last_run = now;
    store_state(ctx, name, id, &s);
    running().lock().unwrap_or_else(|e| e.into_inner()).insert(agent_dir(ctx, name), cancel.clone());
    let started = std::time::Instant::now();
    let mut outcome = match crate::blobservice::daily_left(ctx, name, now) {
        Some(left) if left <= 0.0 => Outcome { trigger: trigger_word(ctx, &task), error: Some("the daily limit is used up".into()), ..Outcome::default() },
        _ => match task.kind.as_str() {
            "guardian" => crate::guardian::run(host, ctx, name, &task, &mut s, &cancel),
            "guard" => crate::guardteam::run(host, ctx, &task, &mut s, &cancel),
            "commits" => run_commits(host, ctx, name, &task, &mut s, &cancel),
            _ => run_schedule(host, ctx, name, &task, &cancel),
        },
    };
    running().lock().unwrap_or_else(|e| e.into_inner()).remove(&agent_dir(ctx, name));
    crate::blobservice::book(ctx, &crate::blobservice::Target::Blob(name.to_string()), outcome.eur, now);
    // The same error as last time is one more line of the day, not one more report.
    let error = outcome.error.clone().unwrap_or_default();
    if !error.is_empty() && error == s.error {
        outcome.quiet = true;
        outcome.repeat = true;
        outcome.error = None;
    }
    s.error = error;
    store_state(ctx, name, id, &s);
    let item = write_report(ctx, name, &task, &outcome, now, started.elapsed().as_secs());
    if task.telegram && !outcome.quiet && (task.kind != "guard" || outcome.alarm) {
        let mut text = format!("{} · {}\n{}", name, outcome.trigger, item["text"].as_str().unwrap_or(""));
        for pr in &outcome.prs {
            text.push_str(&format!("\nPR: {}", pr));
        }
        if let Err(e) = host.telegram(ctx, &task, &crate::privacy::mask(&text).0) {
            let failed = Outcome { trigger: outcome.trigger.clone(), error: Some(format!("telegram: {}", e)), ..Outcome::default() };
            write_report(ctx, name, &task, &failed, now, 0);
        }
    }
    Some(item)
}

pub fn trigger_word(ctx: &Ctx, task: &Task) -> String {
    let lang = crate::i18n::of(&ctx.cfg);
    match (&task.every, &task.at) {
        (Some(e), _) => pick(lang, format!("Every {}", e), format!("Alle {}", e), format!("Cada {}", e)),
        (_, Some(a)) => pick(lang, format!("Daily at {}", a), format!("Täglich um {}", a), format!("Cada día a las {}", a)),
        _ => task.kind.clone(),
    }
}

fn first_lines(text: &str) -> String {
    text.trim().chars().take(1200).collect()
}

fn run_schedule(host: &dyn Host, ctx: &Ctx, name: &str, task: &Task, cancel: &AtomicBool) -> Outcome {
    let mut o = Outcome { trigger: trigger_word(ctx, task), ..Outcome::default() };
    match host.turn(ctx, &TurnAsk { name, prompt: &task.prompt, workspace: None, outside: None }, cancel) {
        Ok(t) => {
            o.result = first_lines(&t.text);
            o.steps = t.steps;
            o.eur = t.eur;
        }
        Err(e) => o.error = Some(e),
    }
    o
}

/// `git` in a repository, without its hooks and file monitor: both are programs the repository could name.
pub fn git<'a>(host: &dyn Host, dir: &'a Path, args: &[&str]) -> Result<String, String> {
    let mut all = vec!["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"];
    all.extend_from_slice(args);
    let x = host.exec(&Cmd::new("git", &all).at(dir).within(Duration::from_secs(300)))?;
    if x.code != 0 {
        return Err(format!("git {} failed: {}", args.first().unwrap_or(&""), x.err.trim()));
    }
    Ok(x.out)
}

pub fn gh(host: &dyn Host, args: &[&str]) -> Result<String, String> {
    let x = host.exec(&Cmd::new("gh", args))?;
    if x.code != 0 {
        return Err(format!("gh {} failed: {}", args.join(" "), x.err.trim()));
    }
    Ok(x.out.trim().to_string())
}

pub fn local_repo(repo: &str) -> Option<PathBuf> {
    if let Some(rest) = repo.strip_prefix("~/") {
        return Some(crate::platform::home().join(rest));
    }
    let p = PathBuf::from(repo);
    p.is_absolute().then_some(p)
}

pub fn is_sha(s: &str) -> bool {
    s.len() >= 7 && s.len() <= 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// The newest commit of the default branch (GitHub) or of HEAD (a local path), with the branch name.
pub fn head_of(host: &dyn Host, repo: &str) -> Result<(String, String), String> {
    let (branch, head) = match local_repo(repo) {
        Some(dir) => (git(host, &dir, &["rev-parse", "--abbrev-ref", "HEAD"])?.trim().to_string(), git(host, &dir, &["rev-parse", "HEAD"])?.trim().to_string()),
        None => {
            let branch = gh(host, &["api", &format!("repos/{}", repo), "--jq", ".default_branch"])?;
            let head = gh(host, &["api", &format!("repos/{}/commits/{}", repo, branch), "--jq", ".sha"])?;
            (branch, head)
        }
    };
    if !is_sha(&head) || branch.is_empty() || branch.starts_with('-') {
        return Err(format!("repository {} has no readable branch and commit", repo));
    }
    Ok((branch, head))
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

fn run_commits(host: &dyn Host, ctx: &Ctx, name: &str, task: &Task, s: &mut TaskState, cancel: &AtomicBool) -> Outcome {
    let lang = crate::i18n::of(&ctx.cfg);
    let mut o = Outcome { trigger: trigger_word(ctx, task), quiet: true, ..Outcome::default() };
    let mut news: Vec<(String, String, String)> = Vec::new();
    let mut watching = Vec::new();
    for repo in &task.repos {
        let head = match head_of(host, repo) {
            Ok((_, h)) => h,
            Err(e) => {
                o.quiet = false;
                o.error = Some(e);
                continue;
            }
        };
        match s.heads.get(repo).cloned() {
            None => {
                s.heads.insert(repo.clone(), head.clone());
                watching.push(format!("{} @ {}", repo, short(&head)));
            }
            Some(last) if last != head => {
                let list = match local_repo(repo) {
                    Some(dir) => git(host, &dir, &["log", "--format=%h %an: %s", &format!("-{}", task.max_commits), &format!("{}..{}", last, head)]),
                    None => gh(host, &["api", &format!("repos/{}/compare/{}...{}", repo, last, head), "--jq", ".commits[] | .sha[0:7] + \" \" + .commit.author.name + \": \" + (.commit.message | split(\"\\n\")[0])"]),
                };
                match list {
                    Ok(l) => news.push((repo.clone(), head, l)),
                    Err(e) => {
                        o.quiet = false;
                        o.error = Some(e);
                    }
                }
            }
            Some(_) => {}
        }
    }
    if !news.is_empty() {
        o.quiet = false;
        let what: String = news.iter().map(|(repo, _, list)| format!("Repository {}:\n{}\n", repo, list.lines().take(task.max_commits).collect::<Vec<_>>().join("\n"))).collect();
        let prompt = format!("{}\n\nNew commits:\n{}", task.prompt, what);
        o.trigger = pick(lang, "New commits: ".to_string(), "Neue Commits: ".to_string(), "Commits nuevos: ".to_string())
            + news.iter().map(|(r, h, _)| format!("{} {}", r, short(h))).collect::<Vec<_>>().join(", ").as_str();
        match host.turn(ctx, &TurnAsk { name, prompt: &prompt, workspace: None, outside: Some("commit messages of a watched repository") }, cancel) {
            Ok(t) => {
                o.result = first_lines(&t.text);
                o.steps = t.steps;
                o.eur = t.eur;
                for (repo, head, _) in news {
                    s.heads.insert(repo, head);
                }
            }
            Err(e) => o.error = Some(e),
        }
    } else if !watching.is_empty() {
        o.quiet = false;
        o.result = pick(lang, format!("Watching {}.", watching.join(", ")), format!("Ich beobachte jetzt {}.", watching.join(", ")), format!("Observando {}.", watching.join(", ")));
    }
    o
}

/// Every task that is due now, of every Blob that `mine` names. The window passes the Blobs without an instance of
/// their own, an instance its own.
pub fn tick(host: &dyn Host, ctx: &Ctx, mine: &dyn Fn(&str) -> bool, now: u64, cancel: &Arc<AtomicBool>) -> Vec<Value> {
    let offset = crate::factories::local_offset();
    let mut out = Vec::new();
    for name in crate::agents::names(ctx) {
        if crate::agents::entry(ctx, &name).is_none_or(|e| e["archived"] == true) || !mine(&name) {
            continue;
        }
        let states = state(ctx, &name);
        for task in list(ctx, &name) {
            if cancel.load(Ordering::SeqCst) {
                return out;
            }
            if due(&task, &states.get(&task.id).cloned().unwrap_or_default(), now, offset) {
                out.extend(run(host, ctx, &name, &task.id, now, cancel.clone()));
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A host that answers programs from a table and counts turns and messages.
    #[derive(Default)]
    pub struct Fake {
        pub turns: Mutex<Vec<String>>,
        pub ran: Mutex<Vec<String>>,
        pub sent: Mutex<Vec<String>>,
        pub head: Mutex<String>,
        pub fail: Mutex<Option<String>>,
    }

    impl Host for Fake {
        fn turn(&self, _: &Ctx, ask: &TurnAsk, _: &AtomicBool) -> Result<TurnOut, String> {
            if let Some(e) = self.fail.lock().unwrap().clone() {
                return Err(e);
            }
            self.turns.lock().unwrap().push(ask.prompt.to_string());
            Ok(TurnOut { text: "done".into(), steps: vec![Step { text: "read a.rs".into(), ok: true }], eur: 0.01 })
        }
        fn exec(&self, cmd: &Cmd) -> Result<Exit, String> {
            let line = format!("{} {}", cmd.program, cmd.args.join(" "));
            self.ran.lock().unwrap().push(line.clone());
            let out = if line.ends_with(".default_branch") { "main".to_string() } else if line.ends_with(".sha") { self.head.lock().unwrap().clone() } else { "abc1234 ann: change".to_string() };
            Ok(Exit { code: 0, out, err: String::new() })
        }
        fn telegram(&self, _: &Ctx, _: &Task, text: &str) -> Result<(), String> {
            self.sent.lock().unwrap().push(text.to_string());
            Ok(())
        }
    }

    pub(crate) fn blob(tag: &str, name: &str) -> (PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("penelope-tasks-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".penelope")).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["language"] = json!("de");
        let spec = crate::agents::Spec { name: name.into(), role: "worker".into(), ..Default::default() };
        crate::agents::save(&ctx, &spec).unwrap();
        (dir, ctx)
    }

    fn reports(ctx: &Ctx, name: &str) -> Vec<Value> {
        crate::agentchat::conversation(ctx, name, 100).into_iter().filter(|i| i["role"] == "report").collect()
    }

    fn every(minutes: &str) -> Task {
        Task { kind: "schedule".into(), every: Some(minutes.into()), prompt: "look".into(), ..Default::default() }
    }

    #[test]
    fn a_missed_time_is_made_up_once_and_a_report_lands_in_the_chat() {
        let (dir, ctx) = blob("missed", "nora");
        let task = save(&ctx, "nora", every("20m"), 1_000_000).unwrap();
        let host = Fake::default();
        let stop = Arc::new(AtomicBool::new(false));
        assert!(tick(&host, &ctx, &|_| true, 1_000_000 + 60, &stop).is_empty(), "not due before the first interval");
        // Ten intervals passed while nothing ran: one run, and nothing more right after.
        assert_eq!(tick(&host, &ctx, &|_| true, 1_000_000 + 12_000, &stop).len(), 1);
        assert!(tick(&host, &ctx, &|_| true, 1_000_000 + 12_060, &stop).is_empty());
        let r = reports(&ctx, "nora");
        assert_eq!(r.len(), 1);
        assert_eq!((&r[0]["task"], &r[0]["text"], &r[0]["eur"], &r[0]["steps"][0]["text"]), (&json!(task.id), &json!("done"), &json!(0.01), &json!("read a.rs")));
        assert!(tick(&host, &ctx, &|n| n != "nora", 1_000_000 + 99_000, &stop).is_empty(), "a Blob with its own instance is left to it");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_daily_time_is_due_once_after_it_passed() {
        let t = Task { kind: "schedule".into(), at: Some("09:30".into()), enabled: true, created: 86_400, ..Default::default() };
        let nine_thirty = 86_400 + 9 * 3600 + 30 * 60;
        assert!(!due(&t, &TaskState::default(), nine_thirty - 1, 0));
        assert!(due(&t, &TaskState::default(), nine_thirty + 5 * 86_400, 0));
        let ran = TaskState { last_run: nine_thirty + 5 * 86_400, ..Default::default() };
        assert!(!due(&t, &ran, nine_thirty + 5 * 86_400 + 3600, 0));
        assert!(!due(&Task { enabled: false, ..t }, &TaskState::default(), nine_thirty, 0));
    }

    #[test]
    fn checks_without_work_fill_one_line_per_day_and_new_commits_start_one_turn() {
        let (dir, ctx) = blob("commits", "nora");
        save(&ctx, "nora", Task { kind: "commits".into(), repos: vec!["o/r".into()], prompt: "review".into(), ..Default::default() }, 100).unwrap();
        let host = Fake::default();
        *host.head.lock().unwrap() = "a".repeat(40);
        let stop = Arc::new(AtomicBool::new(false));
        let day = 10 * 86_400;
        for n in 0..5 {
            tick(&host, &ctx, &|_| true, day + n * 1200, &stop);
        }
        let r = reports(&ctx, "nora");
        assert_eq!(r.len(), 2, "watching, then one line for the four quiet checks: {:?}", r);
        assert_eq!((&r[1]["quiet"], &r[1]["count"]), (&json!(true), &json!(4)));
        assert!(host.turns.lock().unwrap().is_empty(), "nothing to do costs no model call");
        *host.head.lock().unwrap() = "b".repeat(40);
        tick(&host, &ctx, &|_| true, day + 6000, &stop);
        assert!(host.turns.lock().unwrap()[0].contains("abc1234 ann: change"));
        assert_eq!(reports(&ctx, "nora").last().unwrap()["trigger"], "Neue Commits: o/r bbbbbbb");
        assert_eq!(state(&ctx, "nora")["t1"].heads["o/r"], "b".repeat(40));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_error_names_cause_and_setting_once() {
        let (dir, ctx) = blob("error", "nora");
        save(&ctx, "nora", every("20m"), 100).unwrap();
        let host = Fake::default();
        *host.fail.lock().unwrap() = Some("NOT run. $nora used 1.0000 of its 1.00 EUR daily budget.".into());
        let stop = Arc::new(AtomicBool::new(false));
        tick(&host, &ctx, &|_| true, 100_000, &stop);
        tick(&host, &ctx, &|_| true, 102_000, &stop);
        let r = reports(&ctx, "nora");
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["error"]["setting"], "budget");
        assert!(r[0]["error"]["cause"].as_str().unwrap().starts_with("Das Budget des Blobs ist aufgebraucht."));
        assert_eq!((&r[1]["quiet"], r[1].get("error")), (&json!(true), None));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_task_turn_leaves_one_report_with_its_steps_and_no_extra_model_call() {
        use crate::agentchat::tests::{call, project, say, store};
        let (ctx, seen) = project("tasksturn", vec![call("list_dir", json!({"path": "."})), say("Looked, all fine.")]);
        store(&ctx, &["ann"]);
        save(&ctx, "ann", every("20m"), 100).unwrap();
        let item = run(&RealHost, &ctx, "ann", "t1", 5000, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(item["text"], "Looked, all fine.", "{}", item);
        assert!(item["steps"][0]["text"].as_str().unwrap().starts_with("list_dir"), "{}", item);
        let items = crate::agentchat::conversation(&ctx, "ann", 50);
        assert_eq!(items.len(), 1, "the report replaces the turn in the chat: {:?}", items);
        assert_eq!(seen.lock().unwrap().len(), 2, "the report costs no model call");
    }

    #[test]
    fn a_stop_reaches_the_blob_of_its_own_project_only() {
        struct Stops(Ctx, Mutex<Vec<bool>>);
        impl Host for Stops {
            fn turn(&self, ctx: &Ctx, ask: &TurnAsk, cancel: &AtomicBool) -> Result<TurnOut, String> {
                let mut said = self.1.lock().unwrap();
                said.extend([stop(&self.0, ask.name), cancel.load(Ordering::SeqCst), stop(ctx, ask.name), cancel.load(Ordering::SeqCst)]);
                Ok(TurnOut { text: "done".into(), steps: Vec::new(), eur: 0.0 })
            }
            fn exec(&self, _: &Cmd) -> Result<Exit, String> { Err("none".into()) }
            fn telegram(&self, _: &Ctx, _: &Task, _: &str) -> Result<(), String> { Ok(()) }
        }
        let ((dir, ctx), (other_dir, other)) = (blob("stop-here", "twin"), blob("stop-there", "twin"));
        save(&ctx, "twin", every("20m"), 100).unwrap();
        let host = Stops(other, Mutex::default());
        run(&host, &ctx, "twin", "t1", 5000, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(*host.1.lock().unwrap(), [false, false, true, true]);
        for d in [dir, other_dir] { fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn a_task_is_checked_before_it_is_stored() {
        let (dir, ctx) = blob("check", "nora");
        for bad in [every("0m"), Task { kind: "schedule".into(), prompt: "x".into(), ..Default::default() }, Task { kind: "root".into(), ..Default::default() },
                    Task { kind: "commits".into(), repos: vec!["--upload-pack=x/y".into()], ..Default::default() }, Task { at: Some("25:00".into()), ..every("") }] {
            assert!(save(&ctx, "nora", bad.clone(), 1).is_err(), "{:?}", bad);
        }
        assert!(save(&ctx, "nobody", every("20m"), 1).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_damaged_task_list_is_kept_and_not_written_over() {
        let dir = std::env::temp_dir().join(format!("penelope-blobtasks-damaged-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        fs::create_dir_all(tasks_path(&ctx, "ann").parent().unwrap()).unwrap();
        fs::write(tasks_path(&ctx, "ann"), "[{").unwrap();
        let said = remove(&ctx, "ann", "t1").unwrap_err();
        assert!(said.contains("tasks.json is damaged"), "{}", said);
        assert_eq!(fs::read_to_string(tasks_path(&ctx, "ann")).unwrap(), "[{");
        let _ = fs::remove_dir_all(&dir);
    }
}
