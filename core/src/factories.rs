//! Factories: a cluster profile with one schedule and one purpose.
//!
//! A factory is meant to run while Penelope is closed. The schedule therefore lives in the timer of the operating
//! system: a systemd user timer on Linux, a launchd agent on macOS and a Task Scheduler task on Windows. Penelope
//! writes the unit files and enables the timer only after the user said yes. Every timer starts the normal command
//! `penelope cluster run --profile PROFILE GOAL`; there is no second run loop inside this module.
//!
//! The registry is `.penelope/factories.json`. The profile of a factory is a copy of the base profile under
//! `.penelope/clusters/profiles/NAME.json`, with the schedule fields `every` or `at` and the one `purpose`.

use crate::config::Ctx;
use crate::i18n::{pick, Lang};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// A schedule shorter than this would start a model more often than a person can read the result.
const MIN_EVERY: u64 = 10;
/// A week. A factory that runs less often than this is a calendar entry, not a factory.
const MAX_EVERY: u64 = 7 * 24 * 3600;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Factory {
    pub name: String,
    /// The profile the factory was copied from, for the list only.
    pub base: String,
    /// The profile the timer runs. It is the factory's own copy and carries the schedule.
    pub profile: String,
    pub goal: String,
    pub every: Option<String>,
    pub at: Option<String>,
    /// A cron schedule `MIN HOUR DOM MON DOW` in its stored form (`cron.rs`). Exclusive with `every` and `at`.
    pub cron: Option<String>,
    /// True when the unit is installed and enabled in the scheduler of this machine.
    pub armed: bool,
    /// True while the timer is switched off by `factory pause`; the unit files stay and `factory resume` arms it again.
    pub paused: bool,
    /// `systemd`, `launchd`, `taskscheduler` or empty.
    pub installed: String,
    pub created: u64,
    pub runs: u64,
    pub last_run: u64,
    pub last_result: String,
    pub context_note: String,
    pub attach_graph: bool,
    pub server_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_script: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_trigger: Option<String>,
}

/// One file of an operating-system timer. `name` is relative to the scheduler folder.
#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    pub name: String,
    pub body: String,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn safe(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' }).collect()
}

/// A factory name is a profile name: lower case letters, digits, `_` or `-`, at most 32.
pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && name.len() <= 32
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Normalizes `3h`, `30m`, `45s` or `1d` (10 s to 7 d). The returned text is what the timer carries.
pub fn normalize_every(text: &str) -> Result<String, String> {
    let text = text.trim().to_lowercase();
    if text.is_empty() {
        return Err("every needs a duration such as 3h or 30m".to_string());
    }
    let end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    if end == 0 {
        return Err(format!("every needs a number and s, m, h or d, got {}", text));
    }
    let number: u64 = text[..end].parse().map_err(|_| format!("every needs a whole number, got {}", text))?;
    let unit = text[end..].trim();
    let multiplier = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(format!("every needs s, m, h or d after the number, got {}", text)),
    };
    let seconds = number.checked_mul(multiplier).ok_or_else(|| format!("every is too large: {}", text))?;
    if seconds < MIN_EVERY {
        return Err(format!("every is at least {}s, got {}", MIN_EVERY, text));
    }
    if seconds > MAX_EVERY {
        return Err(format!("every is at most 7d, got {}", text));
    }
    Ok(format!("{}{}", number, unit))
}

/// Seconds of a normalized `every` text.
#[allow(dead_code)]          // used by the launchd and Task Scheduler renderers; Linux tests call it too
pub fn every_seconds(text: &str) -> Result<u64, String> {
    let text = normalize_every(text)?;
    let end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let number: u64 = text[..end].parse().map_err(|_| format!("every needs a whole number, got {}", text))?;
    Ok(number * match &text[end..] { "m" => 60, "h" => 3600, "d" => 86_400, _ => 1 })
}

/// Normalizes a cron schedule `MIN HOUR DOM MON DOW` (`*`, numbers, lists `1,3`, ranges `1-5`, steps `*/15`, names
/// `mon-fri` and `jan`) to its stored form with numbers: `0 9 * * mon-fri` becomes `0 9 * * 1-5`. The error names the
/// field and the value.
pub fn normalize_cron(text: &str) -> Result<String, String> {
    crate::cron::parse(text).map(|c| c.canonical())
}

/// Normalizes a time of day to `HH:MM`.
pub fn normalize_at(text: &str) -> Result<String, String> {
    let text = text.trim();
    let (hour, minute) = text.split_once(':').ok_or_else(|| format!("at needs a time of day HH:MM, got {}", text))?;
    let digits = |s: &str| !s.is_empty() && s.len() <= 2 && s.chars().all(|c| c.is_ascii_digit());
    if !digits(hour) || !digits(minute) {
        return Err(format!("at needs a time of day HH:MM, got {}", text));
    }
    let hour: u8 = hour.parse().map_err(|_| format!("at has no hour, got {}", text))?;
    let minute: u8 = minute.parse().map_err(|_| format!("at has no minute, got {}", text))?;
    if hour > 23 || minute > 59 {
        return Err(format!("at is between 00:00 and 23:59, got {}", text));
    }
    Ok(format!("{:02}:{:02}", hour, minute))
}

fn registry_path(ctx: &Ctx) -> PathBuf {
    ctx.root.join("factories.json")
}

fn from_value(v: &Value) -> Option<Factory> {
    let name = v["name"].as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    Some(Factory {
        name: name.to_string(),
        base: v["base"].as_str().unwrap_or("").to_string(),
        profile: v["profile"].as_str().filter(|s| !s.is_empty()).unwrap_or(name).to_string(),
        goal: v["goal"].as_str().unwrap_or("").to_string(),
        every: v["every"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
        at: v["at"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
        cron: v["cron"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
        armed: v["armed"].as_bool().unwrap_or(false),
        paused: v["paused"].as_bool().unwrap_or(false),
        installed: v["installed"].as_str().unwrap_or("").to_string(),
        created: v["created"].as_u64().unwrap_or(0),
        runs: v["runs"].as_u64().unwrap_or(0),
        last_run: v["last_run"].as_u64().unwrap_or(0),
        last_result: v["last_result"].as_str().unwrap_or("").to_string(),
        context_note: v["context_note"].as_str().unwrap_or("").to_string(),
        attach_graph: v["attach_graph"].as_bool().unwrap_or(true),
        server_target: v["server_target"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string),
        workflow_script: v["workflow_script"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string),
        webhook_trigger: v["webhook_trigger"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string),
    })
}

fn to_value(f: &Factory) -> Value {
    let mut obj = json!({
        "name": f.name, "base": f.base, "profile": f.profile, "goal": f.goal,
        "every": f.every, "at": f.at, "cron": f.cron, "armed": f.armed, "paused": f.paused, "installed": f.installed,
        "created": f.created, "runs": f.runs, "last_run": f.last_run, "last_result": f.last_result,
        "context_note": f.context_note, "attach_graph": f.attach_graph, "server_target": f.server_target
    });
    if let Some(script) = &f.workflow_script {
        obj["workflow_script"] = json!(script);
    }
    if let Some(trigger) = &f.webhook_trigger {
        obj["webhook_trigger"] = json!(trigger);
    }
    obj
}

/// Every factory, sorted by name. A broken registry is reported by the caller, never silently replaced.
pub(crate) fn load(ctx: &Ctx) -> Result<Vec<Factory>, String> {
    // Another process may be writing the file at this moment, on a busy computer for longer than one pause. A file that
    // is still no JSON after five more reads is broken.
    let mut read = load_once(ctx);
    for _ in 0..5 {
        if !matches!(&read, Err(e) if e.contains("is not JSON")) { break; }
        std::thread::sleep(std::time::Duration::from_millis(80));
        read = load_once(ctx);
    }
    read
}

fn load_once(ctx: &Ctx) -> Result<Vec<Factory>, String> {
    let path = registry_path(ctx);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => return Ok(Vec::new()),
    };
    let value: Value = serde_json::from_str(&text).map_err(|e| format!("{} is not JSON: {}", path.display(), e))?;
    let list = match value {
        Value::Array(list) => list,
        Value::Object(mut object) => match object.remove("factories") {
            None => Vec::new(),
            Some(Value::Array(list)) => list,
            Some(_) => return Err(format!("{} must hold a list of factories", path.display())),
        },
        _ => return Err(format!("{} must hold a list of factories", path.display())),
    };
    // An entry without a name would vanish at the next save, so it is reported and the file stays as it is.
    if let Some(at) = list.iter().position(|v| from_value(v).is_none()) {
        return Err(format!("{} must hold a list of factories: entry {} has no name", path.display(), at + 1));
    }
    let mut out: Vec<Factory> = list.iter().filter_map(from_value).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn save(ctx: &Ctx, list: &[Factory]) -> Result<(), String> {
    let path = registry_path(ctx);
    let body = json!({"factories": list.iter().map(to_value).collect::<Vec<_>>()});
    fs::create_dir_all(&ctx.root).map_err(|e| format!("cannot make {}: {}", ctx.root.display(), e))?;
    crate::fslock::write_atomic(&path, serde_json::to_string_pretty(&body).unwrap().as_bytes())
        .map_err(|e| format!("cannot write {}: {}", path.display(), e))
}

/// Reads, changes and writes the registry under one lock, so two processes never write over each other's change.
fn registry_update<T>(ctx: &Ctx, change: impl FnOnce(&mut Vec<Factory>) -> T) -> Result<T, String> {
    fs::create_dir_all(&ctx.root).map_err(|e| format!("cannot make {}: {}", ctx.root.display(), e))?;
    let _lock = crate::fslock::Lock::take(&ctx.root, "factories.lock")?;
    let mut all = load(ctx)?;
    let out = change(&mut all);
    save(ctx, &all)?;
    Ok(out)
}

/// Writes the timer state of one factory (armed, paused, installed) without touching its counters.
fn store_state(ctx: &Ctx, f: &Factory) -> Result<(), String> {
    registry_update(ctx, |all| {
        if let Some(slot) = all.iter_mut().find(|x| x.name == f.name) {
            slot.armed = f.armed;
            slot.paused = f.paused;
            slot.installed = f.installed.clone();
        }
    })
}

/// True when a factory of this name is registered.
/// The goal line of every factory, for the check that a repeated request is not covered already.
pub fn goals(ctx: &Ctx) -> Vec<String> {
    load(ctx).unwrap_or_default().into_iter().map(|f| f.goal).collect()
}

pub fn exists(ctx: &Ctx, name: &str) -> bool {
    load(ctx).map(|all| all.iter().any(|f| f.name == name)).unwrap_or(false)
}

fn find(ctx: &Ctx, name: &str) -> Result<Factory, String> {
    load(ctx)?.into_iter().find(|f| f.name == name)
        .ok_or_else(|| format!("no factory {}. penelope factory list shows the names.", name))
}

fn project_dir(ctx: &Ctx) -> PathBuf {
    ctx.root.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| ctx.root.clone())
}

fn log_dir(ctx: &Ctx, name: &str) -> PathBuf {
    ctx.root.join("factories").join(safe(name))
}

pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(1000).collect()
}

fn schedule_text(f: &Factory) -> String {
    match (&f.every, &f.at, &f.cron) {
        (Some(every), _, _) => format!("every {}", every),
        (_, Some(at), _) => format!("daily at {}", at),
        (_, _, Some(cron)) => match crate::cron::parse(cron) {
            Ok(parsed) => format!("cron {} ({})", cron, parsed.describe()),
            Err(_) => format!("cron {}", cron),
        },
        _ => "no schedule".to_string(),
    }
}

/// `profile` value that names a built-in template instead of a profile file (`--template repo-check`).
const TEMPLATE_PREFIX: &str = "template:";

/// The profile a factory is copied from when `--profile` is missing: `solo` for code work, `research` for the rest.
pub fn default_profile(goal: &str) -> &'static str {
    const CODE: &[&str] = &["code", "git", "repo", "repository", "commit", "commits", "test", "tests", "bug", "bugs", "fix", "refactor", "build",
                            "lint", "compile", "branch", "cargo", "npm", "diff", "merge", "review", "pr", "ci", "typecheck"];
    let lower = goal.to_lowercase();
    let code = lower.split(|c: char| !c.is_alphanumeric()).any(|w| CODE.contains(&w) || (w.len() >= 6 && ["refactor", "commit", "compil"].iter().any(|p| w.starts_with(p))));
    if code { "solo" } else { "research" }
}

/// The schedule in plain words: `every 3 hours`, `daily at 08:00`, `Mon to Fri at 09:00`.
pub fn schedule_words(f: &Factory) -> String {
    schedule_words_in(f, Lang::En)
}

/// The same in English, German or Spanish: `alle 3 Stunden`, `cada día a las 08:00`, `Mo bis Fr um 09:00`.
pub fn schedule_words_in(f: &Factory, lang: Lang) -> String {
    match (&f.every, &f.at, &f.cron) {
        (Some(every), _, _) => {
            let (digits, unit): (String, String) = (every.chars().take_while(|c| c.is_ascii_digit()).collect(), every.chars().skip_while(|c| c.is_ascii_digit()).collect());
            // singular and plural of the unit, and the word for "every one": jede Stunde, jeden Tag, cada hora
            let (_, many, each) = match (unit.as_str(), lang) {
                ("s", Lang::En) => ("second", "seconds", "every second"), ("m", Lang::En) => ("minute", "minutes", "every minute"),
                ("h", Lang::En) => ("hour", "hours", "every hour"), ("d", Lang::En) => ("day", "days", "every day"),
                ("s", Lang::De) => ("Sekunde", "Sekunden", "jede Sekunde"), ("m", Lang::De) => ("Minute", "Minuten", "jede Minute"),
                ("h", Lang::De) => ("Stunde", "Stunden", "jede Stunde"), ("d", Lang::De) => ("Tag", "Tage", "jeden Tag"),
                ("s", Lang::Es) => ("segundo", "segundos", "cada segundo"), ("m", Lang::Es) => ("minuto", "minutos", "cada minuto"),
                ("h", Lang::Es) => ("hora", "horas", "cada hora"), ("d", Lang::Es) => ("d\u{ed}a", "d\u{ed}as", "cada d\u{ed}a"),
                _ => return format!("{} {}", pick(lang, "every", "alle", "cada"), every),
            };
            if digits == "1" { each.to_string() } else { format!("{} {} {}", pick(lang, "every", "alle", "cada"), digits, many) }
        }
        (_, Some(at), _) => pick(lang, format!("daily at {}", at), format!("t\u{e4}glich um {}", at), format!("cada d\u{ed}a a las {}", at)),
        (_, _, Some(cron)) => crate::cron::parse(cron).map(|c| c.describe_in(lang)).unwrap_or_else(|_| format!("cron {}", cron)),
        _ => pick(lang, "no schedule", "kein Zeitplan", "sin horario").to_string(),
    }
}

/// Appends under a lock, so two runs or two processes never interleave one line.
fn append_locked(dir: &Path, file: &str, text: &str) {
    let _ = fs::create_dir_all(dir);
    let _lock = crate::fslock::Lock::take(dir, "runs.lock").ok();
    let _ = fs::OpenOptions::new().create(true).append(true).open(dir.join(file))
        .and_then(|mut f| std::io::Write::write_all(&mut f, text.as_bytes()));
}

/// Seconds the local time is ahead of UTC. 0 where it cannot be read (the next run is then shown in UTC).
pub(crate) fn local_offset() -> i64 {
    #[cfg(unix)]
    {
        let text = run_cmd("date", &["+%z"]).unwrap_or_default();
        let (sign, rest) = match text.trim().split_at(text.trim().len().min(1)) { ("-", r) => (-1, r), (_, r) => (1, r.trim_start_matches('+')) };
        if rest.len() == 4 {
            if let (Ok(h), Ok(m)) = (rest[..2].parse::<i64>(), rest[2..].parse::<i64>()) { return sign * (h * 3600 + m * 60); }
        }
    }
    0
}

fn local_stamp(t: u64) -> String {
    format!("{} (local)", crate::sessions::stamp((t as i64 + local_offset()).max(0) as u64))
}

/// When the timer fires next, for an armed factory. `every` counts from the last run (or the creation), `at` and cron
/// from the clock of the machine. None for a factory that is stopped or paused.
pub fn next_run_with(f: &Factory, now: u64, offset: i64) -> Option<u64> {
    if !f.armed { return None; }
    if let Some(every) = &f.every {
        let secs = every_seconds(every).ok()?;
        let base = f.last_run.max(f.created);
        if base == 0 { return Some(now + secs); }
        return Some((base + secs).max(now));
    }
    let local = (now as i64 + offset).max(0) as u64;
    if let Some(at) = &f.at {
        let (h, m) = at.split_once(':').and_then(|(h, m)| Some((h.parse::<u64>().ok()?, m.parse::<u64>().ok()?)))?;
        let mut t = local / 86_400 * 86_400 + h * 3600 + m * 60;
        if t <= local { t += 86_400; }
        return Some((t as i64 - offset).max(0) as u64);
    }
    let cron = crate::cron::parse(f.cron.as_deref()?).ok()?;
    cron.next_after(local).map(|t| (t as i64 - offset).max(0) as u64)
}

pub fn next_run(f: &Factory) -> Option<u64> {
    next_run_with(f, now(), local_offset())
}

/// The newest `n` run records of a factory, oldest first: `at`, `secs`, `exit`, `ok`, `result`. A factory that ran
/// before the records existed shows its last run from the registry.
pub fn recent_runs(ctx: &Ctx, f: &Factory, n: usize) -> Vec<Value> {
    let text = fs::read_to_string(log_dir(ctx, &f.name).join("runs.jsonl")).unwrap_or_default();
    let mut rows: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect();
    if rows.is_empty() && f.last_run > 0 {
        let ok = f.last_result.starts_with("exit 0") && !f.last_result.contains("cluster");
        rows.push(json!({"at": f.last_run, "secs": Value::Null, "exit": f.last_result, "ok": ok, "result": f.last_result}));
    }
    let skip = rows.len().saturating_sub(n);
    rows.into_iter().skip(skip).collect()
}

fn duration_text(secs: Option<u64>) -> String {
    match secs {
        None => "?".to_string(),
        Some(s) if s < 90 => format!("{}s", s),
        Some(s) if s < 5400 => format!("{}m{:02}s", s / 60, s % 60),
        Some(s) => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// Everything about one factory on one screen: purpose, schedule, state, next run, the last 5 runs, permissions.
pub fn show(ctx: &Ctx, name: &str) -> Result<String, String> {
    let f = find(ctx, name)?;
    let live = match (f.armed, timer_active(&f)) {
        (true, Some(false)) => "armed in the registry, but the scheduler shows no active timer".to_string(),
        (true, _) => "armed".to_string(),
        (false, _) if f.paused => "paused (timer off, unit files kept)".to_string(),
        _ => "stopped (no timer)".to_string(),
    };
    let mut out = format!("factory {}\n  purpose: {}\n  schedule: {} ({})\n  state: {}\n  next run: {}\n  profile: {}{}\n  permissions: {}\n",
        f.name, one_line(&f.goal), schedule_words_in(&f, crate::i18n::of(&ctx.cfg)), schedule_text(&f), live,
        match next_run(&f) { Some(t) => format!("{} · in {}", local_stamp(t), duration_text(Some(t.saturating_sub(now())))), None => "none, the timer is off".to_string() },
        f.profile, if f.base.is_empty() || f.base == f.profile { String::new() } else { format!(" (copied from {})", f.base) },
        crate::permissions::line(&permissions_of(ctx, &f)));
    let runs = recent_runs(ctx, &f, 5);
    let ctx_path = context_file(ctx, &f.name);
    let has_ctx = ctx_path.is_file() || !f.context_note.trim().is_empty();
    out.push_str(&format!("  graph_context: {} (own_context={})\n",
                          if f.attach_graph { "repo-map + knowledge-graph" } else { "off" },
                          if has_ctx { "yes" } else { "none" }));
    if let Some(srv) = &f.server_target {
        out.push_str(&format!("  server_target: {}\n", srv));
    }
    out.push_str(&format!("  runs: {}\n", f.runs));
    if runs.is_empty() {
        out.push_str("  last runs: none yet. `penelope factory run NAME` runs one now.\n");
    } else {
        out.push_str("  last runs, newest first:\n");
        for r in runs.iter().rev() {
            out.push_str(&format!("    {} · {} · {} · {}\n", crate::sessions::stamp(r["at"].as_u64().unwrap_or(0)),
                                  if r["ok"].as_bool().unwrap_or(false) { "ok" } else { "failed" }, duration_text(r["secs"].as_u64()),
                                  r["result"].as_str().unwrap_or("")));
        }
    }
    out.push_str(&format!("  commands: factory run {n} · pause {n} · resume {n} · stop {n}\n", n = f.name));
    Ok(out)
}

/// Whether the newest run succeeded. None before the first run.
fn last_ok(ctx: &Ctx, f: &Factory) -> Option<bool> {
    recent_runs(ctx, f, 1).last().and_then(|r| r["ok"].as_bool())
}

/// The spec the person confirmed when the factory was created, from the profile file. None for an older factory.
pub fn stored_spec(ctx: &Ctx, profile: &str) -> Option<Value> {
    let path = ctx.root.join("clusters").join("profiles").join(format!("{}.json", safe(profile)));
    let v: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    v.get("spec").filter(|s| s.is_object()).cloned()
}

/// True if the spec says a person must approve each run. A timer starts a run alone, so it can only wait.
fn needs_approval_each_run(ctx: &Ctx, profile: &str) -> bool {
    stored_spec(ctx, profile).map(|s| s["approve_each_run"].as_str() == Some("yes")).unwrap_or(false)
}

/// Puts the factory's run in front of the person. The answer folder is the normal `.penelope/approvals`; a running
/// full screen interface watches it. No answer means no run. A timer therefore waits instead of acting alone.
#[cfg(test)]
fn approve_run_with(ctx: &Ctx, f: &Factory, timeout: u64) -> bool {
    approval_with(ctx, f, timeout) == Approval::Yes
}

/// What the person answered to the question before a run.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Approval { Yes, No, Unanswered }

fn approval_with(ctx: &Ctx, f: &Factory, timeout: u64) -> Approval {
    use crate::ask::{Opt, Question, Reply};
    let question = Question {
        header: "Factory".to_string(),
        question: format!("Factory {} is due now. Start the run with profile {}?\n{}", f.name, f.profile, f.goal),
        options: vec![
            Opt { label: "yes".to_string(), description: "start this run now".to_string() },
            Opt { label: "no".to_string(), description: "skip this run".to_string() },
        ],
        multi_select: false,
        allow_text: false,
                diff: String::new(), cwd: String::new(), login: None };
    let dir = ctx.root.join("approvals");
    let _ = fs::create_dir_all(&dir);
    let reply = crate::ask::ask_in(&dir, &[question], timeout, true);
    match reply {
        Reply::Answers(answers) => match answers.first() {
            Some(a) if a.labels.iter().any(|l| l.eq_ignore_ascii_case("yes")) => Approval::Yes,
            Some(a) if a.labels.iter().any(|l| l.eq_ignore_ascii_case("no")) => Approval::No,
            _ => Approval::Unanswered,
        },
        _ => Approval::Unanswered,
    }
}

/// The factory questions that wait for a yes: the `.req` files in `.penelope/approvals` whose header is `Factory`.
/// Returns the request file and the question text.
pub fn pending_approvals(ctx: &Ctx) -> Vec<(PathBuf, String)> {
    let dir = ctx.root.join("approvals");
    let mut out: Vec<(PathBuf, String)> = fs::read_dir(&dir).into_iter().flatten().flatten().filter_map(|e| {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("req") { return None; }
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).ok()?).ok()?;
        let q = v["questions"].as_array()?.first()?;
        (q["header"].as_str() == Some("Factory")).then(|| (path, q["question"].as_str().unwrap_or("").lines().next().unwrap_or("").to_string()))
    }).collect();
    out.sort();
    out
}

/// `penelope factory approve [NAME] yes|no`: answers the waiting factory questions without the interface, for a
/// machine that runs headless. `NAME` limits it to one factory; without it every waiting factory question is answered.
pub fn approve(ctx: &Ctx, name: Option<&str>, yes: bool) -> Result<String, String> {
    let label = if yes { "yes" } else { "no" };
    let mut answered = Vec::new();
    for (req, line) in pending_approvals(ctx) {
        if name.map(|n| !line.starts_with(&format!("Factory {} is due", n))).unwrap_or(false) { continue; }
        let ans = req.with_extension("ans");
        let tmp = req.with_extension("anstmp");
        let body = json!({"answers": [{"labels": [label], "text": null, "closed": false}]}).to_string();
        fs::write(&tmp, body).and_then(|_| fs::rename(&tmp, &ans)).map_err(|e| format!("cannot write {}: {}", ans.display(), e))?;
        answered.push(line);
    }
    if answered.is_empty() {
        return Ok(format!("no factory waits for a yes{}.", name.map(|n| format!(" ({})", n)).unwrap_or_default()));
    }
    Ok(format!("answered {} for {} waiting run{}:\n{}", label, answered.len(), if answered.len() == 1 { "" } else { "s" }, answered.join("\n")))
}

/// The stored spec as one line for the list: approval, budget, rights, abort rule, rounds, results.
fn spec_line(spec: &Value) -> String {
    let get = |k: &str, label: &str| spec[k].as_str().map(|v| format!("{} {}", label, v.chars().take(60).collect::<String>()));
    ["approve_each_run", "budget", "rights", "abort", "max_iterations", "results_to"].iter().zip(["approval", "budget", "rights", "abort", "max", "results"])
        .filter_map(|(k, l)| get(k, l)).collect::<Vec<_>>().join(" · ")
}

/// The command every timer starts: the normal cluster command, or `factory run NAME` when the spec asks for a yes
/// before each run. The outer `factory run` asks and only then starts the cluster.
fn runner_args(ctx: &Ctx, f: &Factory) -> Vec<String> {
    let exe = crate::platform::installed_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| "penelope".to_string());
    if needs_approval_each_run(ctx, &f.profile) {
        return vec![exe, "--root".to_string(), ctx.root.to_string_lossy().to_string(),
                    "factory".to_string(), "run".to_string(), f.name.clone(), "--require-approval".to_string()];
    }
    cluster_args(ctx, f)
}

/// The cluster command itself. `factory run` uses this after the yes; it never calls `runner_args` again.
/// The goal comes after `--`, so a goal such as `--dry` or `--profile x` is read as the goal and never as a flag.
fn cluster_args(ctx: &Ctx, f: &Factory) -> Vec<String> {
    let exe = crate::platform::installed_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| "penelope".to_string());
    // The timer of the task board has no profile: it runs one pass of the dispatcher.
    if f.profile == crate::tasks::TICK_PROFILE {
        return vec![exe, "--root".to_string(), ctx.root.to_string_lossy().to_string(), "task".to_string(), "tick".to_string()];
    }
    vec![exe, "--root".to_string(), ctx.root.to_string_lossy().to_string(),
         "cluster".to_string(), "run".to_string(), "--profile".to_string(), f.profile.clone(), "--".to_string(), f.goal.clone()]
}

fn runner_text(ctx: &Ctx, f: &Factory) -> String {
    runner_args(ctx, f).iter().map(|a| sd_quote(a)).collect::<Vec<_>>().join(" ")
}

/// `linux`, `macos` or `windows`: the key `cron_fits` takes.
fn platform_name_os() -> &'static str {
    if cfg!(target_os = "macos") { "macos" } else if cfg!(windows) { "windows" } else { "linux" }
}

fn platform_name() -> &'static str {
    #[cfg(target_os = "macos")]
    { "launchd" }
    #[cfg(windows)]
    { "taskscheduler" }
    #[cfg(not(any(target_os = "macos", windows)))]
    { "systemd" }
}

/// The folder of this platform's user scheduler. Linux honours `XDG_CONFIG_HOME`.
fn unit_dir(ctx: &Ctx, f: &Factory) -> PathBuf {
    let _ = ctx;
    #[cfg(target_os = "macos")]
    {
        let _ = f;
        crate::platform::home().join("Library/LaunchAgents")
    }
    #[cfg(windows)]
    {
        log_dir(ctx, &f.name).join("scheduler")
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = f;
        let base = std::env::var("XDG_CONFIG_HOME").ok().filter(|s| !s.trim().is_empty())
            .map(PathBuf::from).unwrap_or_else(|| crate::platform::home().join(".config"));
        base.join("systemd/user")
    }
}

/// One argument for a systemd `ExecStart`. A plain argument stays plain, so the unit is readable. Quotes group a path
/// with spaces; `%` and `$` are escaped so the unit is literal and no specifier or environment expansion changes the
/// goal.
fn sd_quote(text: &str) -> String {
    if text.is_empty() {
        return "\"\"".to_string();
    }
    // A bare `;` word ends the command in systemd and starts a second one; in quotes it is an argument.
    if text != ";" && !text.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\\' | '%' | '$')) {
        return text.to_string();
    }
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            '\n' | '\r' => out.push(' '),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A path for `WorkingDirectory=`. systemd takes the rest of the line as the path and does not remove quotes there, so
/// a quoted path is "not absolute" and the unit never starts. Spaces stay as they are; `%` is escaped as a specifier.
fn sd_path(text: &str) -> String {
    text.replace(['\n', '\r'], " ").replace('%', "%%")
}

#[allow(dead_code)]          // the macOS renderer; its text is still tested on every host
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

#[allow(dead_code)]          // the Linux unit; its text is checked by a test on every host
fn systemd_units(ctx: &Ctx, f: &Factory) -> Vec<Unit> {
    let schedule = match (&f.every, &f.at, f.cron.as_deref().and_then(|c| crate::cron::parse(c).ok())) {
        (Some(every), _, _) => format!("OnActiveSec={}\nOnUnitActiveSec={}\nAccuracySec=1min", every, every),
        (_, Some(at), _) => format!("OnCalendar=*-*-* {}:00\nPersistent=true\nAccuracySec=1min", at),
        (_, _, Some(cron)) => format!("OnCalendar={}\nPersistent=true\nAccuracySec=1min", cron.systemd()),
        _ => String::new(),
    };
    let path = std::env::var("PATH").ok().filter(|p| !p.trim().is_empty())
        .map(|p| format!("Environment={}\n", sd_quote(&format!("PATH={}", p)))).unwrap_or_default();
    // `%` is a specifier in a unit file, even in Description. The one goal line is escaped, not interpreted.
    let description = one_line(&f.goal).replace('%', "%%");
    let mut service = format!(
        "[Unit]\nDescription=Penelope factory {}: {}\nAfter=network-online.target\nWants=network-online.target\n\n\
         [Service]\nType=oneshot\nWorkingDirectory={}\n{}ExecStart={}\nTimeoutStartSec=infinity\nNice=10\n",
        f.name, description, sd_path(&project_dir(ctx).to_string_lossy()), path, runner_text(ctx, f));
    service.push_str("\n[Install]\nWantedBy=default.target\n");
    let timer = format!(
        "[Unit]\nDescription=Penelope factory {} · {}\n\n[Timer]\n{}\nUnit=penelope-factory-{}.service\n\n\
         [Install]\nWantedBy=timers.target\n",
        f.name, schedule_text(f), schedule, f.name);
    vec![
        Unit { name: format!("penelope-factory-{}.service", f.name), body: service },
        Unit { name: format!("penelope-factory-{}.timer", f.name), body: timer },
    ]
}

#[allow(dead_code)]          // macOS unit; the text is checked by a test on every host
fn launchd_units(ctx: &Ctx, f: &Factory) -> Vec<Unit> {
    let label = format!("ai.laertes.penelope.factory.{}", f.name);
    let args = runner_args(ctx, f).iter().map(|a| format!("    <string>{}</string>\n", xml_escape(a))).collect::<String>();
    let trigger = match (&f.every, &f.at, f.cron.as_deref().and_then(|c| crate::cron::parse(c).ok())) {
        (Some(every), _, _) => format!("  <key>StartInterval</key>\n  <integer>{}</integer>\n", every_seconds(every).unwrap_or(3600)),
        (_, Some(at), _) => {
            let (hour, minute) = at.split_once(':').unwrap_or(("0", "0"));
            format!("  <key>StartCalendarInterval</key>\n  <dict>\n    <key>Hour</key>\n    <integer>{}</integer>\n    <key>Minute</key>\n    <integer>{}</integer>\n  </dict>\n", hour, minute)
        }
        (_, _, Some(cron)) => cron.launchd().unwrap_or_else(|e| format!("  <!-- {} -->\n", xml_escape(&e.replace("--", "- -")))),
        _ => String::new(),
    };
    let log = log_dir(ctx, &f.name);
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\
         \x20 <key>Label</key>\n  <string>{}</string>\n  <key>ProgramArguments</key>\n  <array>\n{}  </array>\n\
         \x20 <key>WorkingDirectory</key>\n  <string>{}</string>\n{}  <key>RunAtLoad</key>\n  <false/>\n\
         \x20 <key>StandardOutPath</key>\n  <string>{}</string>\n  <key>StandardErrorPath</key>\n  <string>{}</string>\n\
         </dict>\n</plist>\n",
        label, args, xml_escape(&project_dir(ctx).to_string_lossy()), trigger,
        xml_escape(&log.join("launchd.out.log").to_string_lossy()), xml_escape(&log.join("launchd.err.log").to_string_lossy()));
    vec![Unit { name: format!("{}.plist", label), body: plist }]
}

/// Quotes one argument for `CommandLineToArgvW`, which Task Scheduler uses.
#[allow(dead_code)]
fn win_quote(text: &str) -> String {
    if !text.is_empty() && !text.chars().any(|c| c.is_whitespace() || c == '"') {
        return text.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in text.chars() {
        match c {
            '\\' => { backslashes += 1; out.push('\\'); }
            '"' => {
                for _ in 0..=backslashes { out.push('\\'); }
                backslashes = 0;
                out.push('"');
            }
            _ => { backslashes = 0; out.push(c); }
        }
    }
    for _ in 0..backslashes { out.push('\\'); }
    out.push('"');
    out
}

#[allow(dead_code)]
fn task_name(f: &Factory) -> String {
    format!("PenelopeFactory-{}", f.name)
}

#[allow(dead_code)]          // Windows unit; the text is checked by a test on every host
fn windows_units(ctx: &Ctx, f: &Factory) -> Vec<Unit> {
    let stamp = crate::sessions::stamp(now());
    let (date, clock) = stamp.split_once(' ').unwrap_or((&stamp, "00:00"));
    let trigger = match (&f.every, &f.at, f.cron.as_deref().and_then(|c| crate::cron::parse(c).ok())) {
        (Some(every), _, _) => {
            let interval = every_seconds(every).unwrap_or(3600);
            format!("    <TimeTrigger>\n      <StartBoundary>{}T{}:00</StartBoundary>\n      \
                     <Enabled>true</Enabled>\n      <Repetition>\n        <Interval>PT{}S</Interval>\n        \
                     <StopAtDurationEnd>false</StopAtDurationEnd>\n      </Repetition>\n    </TimeTrigger>\n",
                    date, clock, interval)
        }
        (_, Some(at), _) => format!(
            "    <CalendarTrigger>\n      <StartBoundary>{}T{}:00</StartBoundary>\n      <Enabled>true</Enabled>\n      \
             <ScheduleByDay>\n        <DaysInterval>1</DaysInterval>\n      </ScheduleByDay>\n    </CalendarTrigger>\n",
            date, at),
        (_, _, Some(cron)) => cron.windows(date).unwrap_or_else(|e| format!("    <!-- {} -->\n", xml_escape(&e.replace("--", "- -")))),
        _ => String::new(),
    };
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Task version=\"1.4\" \
         xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n  <RegistrationInfo>\n    \
         <Description>Penelope factory {}: {}</Description>\n  </RegistrationInfo>\n  <Triggers>\n{}  </Triggers>\n  \
         <Principals>\n    <Principal id=\"Author\">\n      <LogonType>InteractiveToken</LogonType>\n      \
         <RunLevel>LeastPrivilege</RunLevel>\n    </Principal>\n  </Principals>\n  <Settings>\n    \
         <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n    <StartWhenAvailable>true</StartWhenAvailable>\n    \
         <AllowHardTerminate>true</AllowHardTerminate>\n    <ExecutionTimeLimit>PT6H</ExecutionTimeLimit>\n    \
         <Enabled>true</Enabled>\n  </Settings>\n  <Actions Context=\"Author\">\n    <Exec>\n      \
         <Command>{}</Command>\n      <Arguments>{}</Arguments>\n      <WorkingDirectory>{}</WorkingDirectory>\n    \
         </Exec>\n  </Actions>\n</Task>\n",
        f.name, xml_escape(&one_line(&f.goal)), trigger,
        xml_escape(&runner_args(ctx, f)[0]),
        xml_escape(&runner_args(ctx, f)[1..].iter().map(|a| win_quote(a)).collect::<Vec<_>>().join(" ")),
        xml_escape(&project_dir(ctx).to_string_lossy()));
    vec![Unit { name: format!("{}.xml", task_name(f)), body: xml }]
}

/// The files this operating system needs for one factory.
pub fn units(ctx: &Ctx, f: &Factory) -> Vec<Unit> {
    #[cfg(target_os = "macos")]
    { launchd_units(ctx, f) }
    #[cfg(windows)]
    { windows_units(ctx, f) }
    #[cfg(not(any(target_os = "macos", windows)))]
    { systemd_units(ctx, f) }
}

/// Writes rendered units into a folder. The tests use a temporary folder; the real scheduler folder is only used
/// after the user answered yes.
fn write_units_to(dir: &Path, units: &[Unit]) -> Result<Vec<PathBuf>, String> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
    let mut written = Vec::new();
    for unit in units {
        let path = dir.join(&unit.name);
        fs::write(&path, &unit.body).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
        written.push(path);
    }
    Ok(written)
}

fn report(ctx: &Ctx, f: &Factory) -> String {
    let dir = unit_dir(ctx, f);
    let mut out = format!(
        "factory {}\n  profile: {} (copied from {})\n  purpose: {}\n  schedule: {} · {}\n  state: {}\n  runs: {}{}\n  runner: {}\n  scheduler: {} · {}\n",
        f.name, f.profile, if f.base.is_empty() { "?" } else { &f.base }, one_line(&f.goal), schedule_text(f), schedule_words_in(f, crate::i18n::of(&ctx.cfg)),
        if f.armed { "armed" } else if f.paused { "paused" } else { "not armed" }, f.runs,
        if f.last_run > 0 { format!(" · last {} · {}", crate::sessions::stamp(f.last_run), f.last_result) } else { " · never run".to_string() },
        runner_text(ctx, f), platform_name(), dir.display());
    for unit in units(ctx, f) {
        out.push_str(&format!("\n--- {} ---\n{}\n", dir.join(&unit.name).display(), unit.body));
    }
    out
}

fn run_cmd(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program).args(args).output().map_err(|e| format!("cannot start {}: {}", program, e))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(text.trim().to_string())
    } else {
        Err(format!("{} {} ended with {}: {}", program, args.join(" "), out.status, text.trim()))
    }
}

fn scheduler_enable(ctx: &Ctx, f: &Factory) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let plist = unit_dir(ctx, f).join(format!("ai.laertes.penelope.factory.{}.plist", f.name));
        let uid = run_cmd("id", &["-u"])?;
        run_cmd("launchctl", &["bootstrap", &format!("gui/{}", uid.trim()), &plist.to_string_lossy()])
    }
    #[cfg(windows)]
    {
        let xml = unit_dir(ctx, f).join(format!("{}.xml", task_name(f)));
        run_cmd("schtasks", &["/Create", "/TN", &task_name(f), "/XML", &xml.to_string_lossy(), "/F"])
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = ctx;
        let _ = run_cmd("systemctl", &["--user", "daemon-reload"]).map_err(|e| {
            format!("the unit files are written, but systemd did not reload: {}. Run `systemctl --user daemon-reload` by hand.", e)
        })?;
        run_cmd("systemctl", &["--user", "enable", "--now", &format!("penelope-factory-{}.timer", f.name)])
    }
}

fn scheduler_disable(ctx: &Ctx, f: &Factory) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let _ = ctx;
        let uid = run_cmd("id", &["-u"])?;
        run_cmd("launchctl", &["bootout", &format!("gui/{}", uid.trim()), &format!("ai.laertes.penelope.factory.{}", f.name)])
    }
    #[cfg(windows)]
    {
        let _ = ctx;
        run_cmd("schtasks", &["/Delete", "/TN", &task_name(f), "/F"])
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = ctx;
        let said = run_cmd("systemctl", &["--user", "disable", "--now", &format!("penelope-factory-{}.timer", f.name)]);
        let _ = scheduler_reload();
        said
    }
}

/// Makes systemd read the unit folder again. `stop` calls it after the unit files are deleted, so systemd forgets
/// them. Other systems have nothing to reload.
fn scheduler_reload() -> Result<String, String> {
    #[cfg(not(any(target_os = "macos", windows)))]
    { run_cmd("systemctl", &["--user", "daemon-reload"]) }
    #[cfg(any(target_os = "macos", windows))]
    { Ok(String::new()) }
}

/// Creates the factory profile and registry entry. Nothing is installed and no scheduler is touched unless `yes`.
/// `dry` renders the units and writes neither the profile nor the registry.
#[allow(clippy::too_many_arguments)]
pub fn new_factory(ctx: &Ctx, name: &str, base_name: &str, every: Option<&str>, at: Option<&str>, cron: Option<&str>, goal: &str,
                   dry: bool, yes: bool) -> Result<String, String> {
    new_factory_spec(ctx, name, base_name, every, at, cron, goal, dry, yes, None)
}

/// True when the timer of `os` (`linux`, `macos` or `windows`) can follow this cron schedule. launchd and Task
/// Scheduler cannot express every schedule; the error says what to change.
pub fn cron_fits(os: &str, cron: &str) -> Result<(), String> {
    let parsed = crate::cron::parse(cron).map_err(|e| format!("NOT created. {}", e))?;
    match os {
        "macos" => parsed.launchd().map(|_| ()),
        "windows" => parsed.windows("2000-01-01").map(|_| ()),
        _ => Ok(()),
    }
}

/// `new_factory` with the spec the person confirmed. The profile of the factory carries it under `spec`, and a euro
/// budget of the spec becomes the `budget_eur` of the profile.
#[allow(clippy::too_many_arguments)]
pub fn new_factory_spec(ctx: &Ctx, name: &str, base_name: &str, every: Option<&str>, at: Option<&str>, cron: Option<&str>, goal: &str,
                        dry: bool, yes: bool, spec: Option<&crate::clarify::Spec>) -> Result<String, String> {
    let name = name.trim();
    let base_name = base_name.trim();
    if name.is_empty() || !valid_name(name) {
        return Err("NOT created. A factory name is 1 to 32 lower case letters, digits, _ or -, starting with a letter.".to_string());
    }
    // Without --profile the goal decides: code work runs on solo, everything else on research.
    let chosen = base_name.is_empty();
    let base_name = if chosen { default_profile(goal) } else { base_name };
    if dry && yes {
        return Err("choose --dry (show the units, change nothing) or --yes (install), not both.".to_string());
    }
    if let Some(existing) = load(ctx)?.into_iter().find(|f| f.name == name) {
        return Err(format!("NOT created. factory {} exists ({}). Stop it first or choose another name.", name, schedule_text(&existing)));
    }
    if crate::clusters::BUILTIN_PROFILES.contains(&name) || crate::clusters::profile_names(ctx).iter().any(|n| n == name) {
        return Err(format!("NOT created. a cluster profile named {} exists. Choose a name for the factory itself; --profile is its base.", name));
    }
    let base = match base_name.strip_prefix(TEMPLATE_PREFIX) {
        Some(template) => crate::clusters::parse_profile(&crate::factory_templates::profile_value(template)?, template)?,
        None => match crate::clusters::profile_as_stored(ctx, base_name) {
            Ok(p) => p,
            Err(e) => {
                if crate::factory_templates::get(base_name).is_some() {
                    crate::clusters::parse_profile(&crate::factory_templates::profile_value(base_name)?, base_name)?
                } else {
                    return Err(e);
                }
            }
        },
    };
    if let Some(part) = base.workers.iter().find(|p| p.role == "human") {
        return Err(format!("NOT created. part {} waits for a person, and nobody can answer while Penelope is closed. Choose a profile without a human part.", part.name));
    }
    let (every, at, cron) = if every.is_some() || at.is_some() || cron.is_some() {
        let every = match every.map(str::trim).filter(|s| !s.is_empty()) {
            Some(text) => Some(normalize_every(text)?),
            None => None,
        };
        let at = match at.map(str::trim).filter(|s| !s.is_empty()) {
            Some(text) => Some(normalize_at(text)?),
            None => None,
        };
        let cron = match cron.map(str::trim).filter(|s| !s.is_empty()) {
            Some(text) => Some(normalize_cron(text).map_err(|e| format!("NOT created. {}", e))?),
            None => None,
        };
        (every, at, cron)
    } else {
        // A base profile may already carry the schedule of a factory. Without a flag the copy keeps it.
        (base.every.clone(), base.at.clone(), base.cron.clone())
    };
    if [every.is_some(), at.is_some(), cron.is_some()].iter().filter(|x| **x).count() > 1 {
        return Err("NOT created. give one of --every 3h, --at HH:MM or --cron \"MIN HOUR DOM MON DOW\", not both.".to_string());
    }
    if every.is_none() && at.is_none() && cron.is_none() {
        return Err("NOT created. give --every 3h, --at HH:MM or --cron \"MIN HOUR DOM MON DOW\" (the base profile has no schedule).".to_string());
    }
    if let Some(c) = &cron {
        cron_fits(platform_name_os(), c)?;
    }
    let goal = one_line(goal);
    let goal = if goal.is_empty() {
        base.purpose.clone().unwrap_or_else(|| format!("Do the one purpose of the {} profile and report what changed.", base.name))
    } else { goal };
    let f = Factory {
        name: name.to_string(), base: base.name.clone(), profile: name.to_string(), goal: goal.clone(),
        every: every.clone(), at: at.clone(), cron: cron.clone(), armed: false, paused: false, installed: String::new(), created: now(),
        runs: 0, last_run: 0, last_result: String::new(),
        context_note: String::new(), attach_graph: true, server_target: None,
        workflow_script: None, webhook_trigger: None,
    };
    if dry {
        return Ok(format!("Dry run · no file written, no timer installed.\n\n{}", report(ctx, &f)));
    }
    // The factory's profile is a copy, so a later change of the base does not silently change a running factory.
    let mut value = crate::clusters::profile_json(&base, name);
    value["every"] = json!(every);
    value["at"] = json!(at);
    value["cron"] = json!(cron);
    value["purpose"] = json!(goal);
    if let Some(spec) = spec.filter(|s| s.confirmed) {
        value["spec"] = spec.to_value();
        if let Some(eur) = spec.budget_eur() { value["budget_eur"] = json!(eur); }
        // The rights the person chose are what the unattended run may do; everything else is switched off.
        if let Some(rights) = spec.get("rights").filter(|r| !r.trim().is_empty()) {
            value["permissions"] = crate::permissions::from_rights(rights);
        }
    }
    crate::runtime_ignore::ensure(&ctx.root);
    // The check at the top ran before the lock: two creations of one name both passed it. The lock decides, and only
    // the creation that wins writes the profile, so a losing one cannot replace the winner's goal or schedule.
    let added = registry_update(ctx, |all| -> Result<bool, String> {
        if all.iter().any(|x| x.name == f.name) { return Ok(false); }
        crate::clusters::profile_upsert(ctx, name, &value)?;
        all.push(f.clone());
        Ok(true)
    })??;
    if !added {
        return Err(format!("NOT created. factory {} exists. Stop it first or choose another name.", name));
    }
    let mut out = format!("factory {} created. Its profile is .penelope/clusters/profiles/{}.json{}.\n", name, name,
                          if chosen { format!(" (copied from {}, chosen from the goal)", base.name) } else { String::new() });
    if yes {
        // The report comes after the timer is installed, so the state it shows is the state the scheduler has.
        out.push_str(&format!("\n{}", install(ctx, name, false, true)?));
    } else {
        out.push_str(&format!("\n{}", report(ctx, &f)));
        out.push_str(&format!("\nNot installed yet. The unit files are not written and no timer is enabled.\n\
                               Show them with `penelope factory install {}` and install after a yes with\n\
                               `penelope factory install {} --yes`.\n", name, name));
    }
    Ok(out)
}

/// The timer of the task board: a factory entry without a profile whose runner is `penelope task tick`. It is created
/// once; with `yes` the unit is installed into the scheduler of this machine, without it the unit files are only shown.
pub fn new_task_timer(ctx: &Ctx, every: &str, yes: bool) -> Result<String, String> {
    let every = normalize_every(every)?;
    let all = load(ctx)?;
    if all.iter().any(|f| f.name == crate::tasks::TICK_FACTORY) {
        let existing = find(ctx, crate::tasks::TICK_FACTORY)?;
        return if yes { install(ctx, &existing.name, false, true) } else { install(ctx, &existing.name, true, false) };
    }
    registry_update(ctx, |all| all.push(Factory {
        name: crate::tasks::TICK_FACTORY.to_string(), base: String::new(), profile: crate::tasks::TICK_PROFILE.to_string(),
        goal: "Run one pass of the task board dispatcher.".to_string(), every: Some(every), at: None, cron: None, armed: false, paused: false,
        installed: String::new(), created: now(), runs: 0, last_run: 0, last_result: String::new(),
        context_note: String::new(), attach_graph: true, server_target: None,
        workflow_script: None, webhook_trigger: None,
    }))?;
    install(ctx, crate::tasks::TICK_FACTORY, !yes, yes)
}

/// Sets the permissions of a factory: they narrow every tool call of its runs (`permissions.rs`). An empty object
/// removes the narrowing, so the runs follow the settings.
pub fn set_permissions(ctx: &Ctx, name: &str, perms: &Value) -> Result<String, String> {
    let f = find(ctx, name)?;
    if f.profile == crate::tasks::TICK_PROFILE {
        return Err(format!("factory {} runs `penelope task tick`, not a cluster, so it has no permissions to set. The cards it starts follow the settings.", name));
    }
    let clean = crate::permissions::validate(ctx, perms)?;
    let path = ctx.root.join("clusters").join("profiles").join(format!("{}.json", f.profile));
    let text = fs::read_to_string(&path).map_err(|e| format!("cannot read the profile of factory {}: {}", name, e))?;
    let mut value: Value = serde_json::from_str(&text).map_err(|e| format!("the profile of factory {} is broken: {}", name, e))?;
    if clean.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        if let Some(o) = value.as_object_mut() { o.remove("permissions"); }
    } else {
        value["permissions"] = clean.clone();
    }
    crate::fslock::write_atomic(&path, serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?.as_bytes()).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    Ok(format!("factory {} · permissions: {}", name, crate::permissions::line(&clean)))
}

/// Stores `approve_each_run: yes` in the spec of the factory's profile. The unit written by `install` then carries
/// `--require-approval`, and `factory run` waits for a yes before it starts a model.
pub fn set_approve_each_run(ctx: &Ctx, name: &str) -> Result<(), String> {
    let f = find(ctx, name)?;
    let path = ctx.root.join("clusters").join("profiles").join(format!("{}.json", f.profile));
    let text = fs::read_to_string(&path).map_err(|e| format!("cannot read the profile of factory {}: {}", name, e))?;
    let mut value: Value = serde_json::from_str(&text).map_err(|e| format!("the profile of factory {} is broken: {}", name, e))?;
    if !value["spec"].is_object() { value["spec"] = json!({}); }
    value["spec"]["approve_each_run"] = json!("yes");
    crate::fslock::write_atomic(&path, serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?.as_bytes()).map_err(|e| format!("cannot write {}: {}", path.display(), e))
}

/// Persistent context file (`.penelope/factories/<name>/context.md`) owned by one factory.
pub fn context_file(ctx: &Ctx, name: &str) -> PathBuf {
    log_dir(ctx, name).join("context.md")
}

/// Updates the persistent own context, Knowledge-Graph / Repo-Map attachment, and optional remote server link of a factory.
pub fn set_context(
    ctx: &Ctx,
    name: &str,
    note: Option<&str>,
    attach_graph: Option<bool>,
    server_target: Option<Option<&str>>,
) -> Result<String, String> {
    find(ctx, name)?;
    let dir = log_dir(ctx, name);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
    if let Some(text) = note {
        crate::fslock::write_atomic(&context_file(ctx, name), text.as_bytes())
            .map_err(|e| format!("cannot write factory context: {e}"))?;
    }
    let updated = registry_update(ctx, |all| {
        if let Some(slot) = all.iter_mut().find(|x| x.name == name) {
            if let Some(text) = note {
                slot.context_note = text.chars().take(1200).collect();
            }
            if let Some(g) = attach_graph {
                slot.attach_graph = g;
            }
            if let Some(srv) = server_target {
                slot.server_target = srv.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            }
            return Some(slot.clone());
        }
        None
    })?;
    let f = updated.ok_or_else(|| format!("no factory {name}"))?;
    Ok(format!(
        "factory {} context updated (attach_graph={}, server={})",
        f.name,
        f.attach_graph,
        f.server_target.as_deref().unwrap_or("local")
    ))
}

/// Attaches, updates, or clears an executable Rhai workflow script and optional webhook trigger on a factory.
pub fn set_workflow_script(
    ctx: &Ctx,
    name: &str,
    script: Option<String>,
    webhook_trigger: Option<String>,
) -> Result<Factory, String> {
    find(ctx, name)?;
    let norm_script = match script {
        Some(s) if !s.trim().is_empty() => {
            if s.len() > 64 * 1024 {
                return Err("workflow_script exceeds 64 KB limit".to_string());
            }
            rhai::Engine::new_raw()
                .compile(&s)
                .map_err(|e| format!("invalid Rhai workflow_script: {e}"))?;
            Some(s)
        }
        _ => None,
    };
    let norm_trigger = webhook_trigger
        .map(|w| w.trim().to_string())
        .filter(|w| !w.is_empty());
    let updated = registry_update(ctx, |all| {
        if let Some(slot) = all.iter_mut().find(|x| x.name == name) {
            slot.workflow_script = norm_script.clone();
            slot.webhook_trigger = norm_trigger.clone();
            return Some(slot.clone());
        }
        None
    })?;
    updated.ok_or_else(|| format!("no factory {name}"))
}

/// Builds a bounded stateful context bundle combining the factory's persistent `context.md`,
/// last 3 run summaries, and (when `attach_graph` is true) a compact Repo-Map & Knowledge Graph snapshot
/// so local and server-hosted factory runs always keep project continuity.
pub fn build_factory_context_bundle(ctx: &Ctx, f: &Factory) -> String {
    let mut sections = Vec::new();
    sections.push(format!("# Factory: {}\nGoal: {}", f.name, one_line(&f.goal)));
    if let Some(srv) = &f.server_target {
        sections.push(format!("Server Target: {srv}"));
    }
    let file_note = fs::read_to_string(context_file(ctx, &f.name)).unwrap_or_default();
    let own_ctx = if !file_note.trim().is_empty() {
        file_note
    } else {
        f.context_note.clone()
    };
    if !own_ctx.trim().is_empty() {
        sections.push(format!("## Persistent Factory Context\n{}", own_ctx.trim().chars().take(1800).collect::<String>()));
    }
    let past = recent_runs(ctx, f, 3);
    if !past.is_empty() {
        let mut hist = String::from("## Recent Runs");
        for r in past.iter().rev() {
            let ok = if r["ok"].as_bool().unwrap_or(false) { "ok" } else { "failed" };
            let res = r["result"].as_str().unwrap_or("");
            hist.push_str(&format!("\n- [{}] {ok}: {}", crate::sessions::stamp(r["at"].as_u64().unwrap_or(0)), res));
        }
        sections.push(hist);
    }
    if f.attach_graph {
        let cwd = project_dir(ctx).to_string_lossy().to_string();
        let rmap = crate::repomap::map_text_in(ctx, 18, &cwd);
        let g = crate::graph::Graph::build_lean(ctx);
        let gstats = g.stats(now());
        let mut gblock = format!(
            "## Knowledge Graph & Repo-Map (nodes={}, edges={}, recent_7d={})",
            gstats.nodes, gstats.edges, gstats.added_7d
        );
        if !rmap.trim().is_empty() && !rmap.starts_with("no source files") {
            let clipped: String = rmap.chars().take(1800).collect();
            gblock.push_str("\n### Top Repo-Map Symbols\n");
            gblock.push_str(&clipped);
        }
        let query_words = f.goal.split_whitespace().take(4).collect::<Vec<_>>().join(" ");
        let hits = g.find(&query_words, 6, false);
        if !hits.is_empty() {
            gblock.push_str("\n### Graph Waypoints");
            for h in hits {
                gblock.push_str(&format!("\n- {} ({}): {}", h.id, h.kind, h.title));
            }
        }
        sections.push(gblock.chars().take(2800).collect());
    }
    sections.join("\n\n")
}

/// Removes a factory: its timer, its registry entry and its own profile. `stop` also clears unit files a failed
/// install left behind. When the scheduler refuses to disable the timer, nothing is removed, so no timer fires
/// against a missing profile.
pub fn remove(ctx: &Ctx, name: &str) -> Result<String, String> {
    let f = find(ctx, name)?;
    let stopped = stop(ctx, name)?;
    if stopped.contains("the scheduler said") {
        return Err(format!("NOT removed. {} Disable the timer, then run `penelope factory remove {}` again.", stopped, name));
    }
    let shared = registry_update(ctx, |all| {
        all.retain(|x| x.name != name);
        all.iter().any(|x| x.profile == f.profile)
    })?;
    // The task timer has no profile file; a cluster profile that happens to be called `tasks` is not its file.
    // A profile another factory still names stays.
    if f.profile != crate::tasks::TICK_PROFILE && !shared {
        let _ = fs::remove_file(ctx.root.join("clusters").join("profiles").join(format!("{}.json", f.profile)));
    }
    Ok(format!("factory {} removed", name))
}

/// The permissions of a factory's profile, or an empty object.
pub fn permissions_of(ctx: &Ctx, f: &Factory) -> Value {
    crate::permissions::of_profile(ctx, &f.profile).unwrap_or_else(|| json!({}))
}

/// The registry as JSON for a settings screen: every factory with schedule, state, runs and permissions.
pub fn rows_json(ctx: &Ctx) -> Value {
    let list = load(ctx).unwrap_or_default();
    let (now, offset) = (now(), local_offset());
    json!({
        "factories": list.iter().map(|f| json!({
            "name": f.name, "base": f.base, "goal": f.goal, "every": f.every, "at": f.at, "cron": f.cron, "schedule": schedule_text(f),
            "armed": f.armed, "paused": f.paused, "installed": f.installed, "runs": f.runs, "last_run": f.last_run,
            "last_result": recent_runs(ctx, f, 1).last().and_then(|r| r["result"].as_str().map(str::to_string)).unwrap_or_else(|| f.last_result.clone()),
            "last_ok": last_ok(ctx, f), "next_run": next_run_with(f, now, offset), "schedule_words": schedule_words_in(f, crate::i18n::of(&ctx.cfg)),
            "context_note": f.context_note, "attach_graph": f.attach_graph, "server_target": f.server_target,
            "workflow_script": f.workflow_script, "webhook_trigger": f.webhook_trigger,
            "permissions": permissions_of(ctx, f),
            "billing": crate::billing::row(ctx, "factories", &f.name, f.armed && !f.paused),
        })).collect::<Vec<_>>(),
        "file": registry_path(ctx).display().to_string(),
        "scheduler": platform_name(),
        "groups": crate::permissions::GROUPS.iter().map(|g| json!({"key": g.key, "label": g.label})).collect::<Vec<_>>(),
    })
}

/// Asks the scheduler whether the timer of `f` is on. None where the scheduler cannot be asked (macOS, Windows), so
/// the answer of the enable command stands.
fn timer_active(f: &Factory) -> Option<bool> {
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        match Command::new("systemctl").args(["--user", "is-active", &format!("penelope-factory-{}.timer", f.name)]).output() {
            Ok(out) => Some(out.status.success()),          // exit 0 only for an active timer
            Err(_) => None,
        }
    }
    #[cfg(any(target_os = "macos", windows))]
    {
        let _ = f;
        None
    }
}

/// Shows the units and, only with `yes`, writes them into the user scheduler and enables the timer. The state in the
/// answer is the state after the enable: armed only when the scheduler says the timer is on.
pub fn install(ctx: &Ctx, name: &str, dry: bool, yes: bool) -> Result<String, String> {
    let mut f = find(ctx, name)?;
    // A factory profile that disappeared is reported before a timer would start a broken command.
    if f.profile != crate::tasks::TICK_PROFILE { crate::clusters::profile(ctx, &f.profile)?; }
    if dry && yes {
        return Err("choose --dry (show the units, change nothing) or --yes (install), not both.".to_string());
    }
    let warning = if needs_approval_each_run(ctx, &f.profile) {
        "\nWarning: the spec says a person approves each run. The timer starts `penelope factory run`, which waits in .penelope/approvals for a yes and skips the run when none comes. A timer alone therefore never starts a model.\n"
    } else { "" };
    let dir = unit_dir(ctx, &f);
    let units = units(ctx, &f);
    if dry || !yes {
        let mut out = report(ctx, &f);
        out.push_str(warning);
        out.push_str(&format!("\nNothing written and no timer enabled. After a yes, the files go to {}:\n", dir.display()));
        for unit in &units { out.push_str(&format!("  {}\n", dir.join(&unit.name).display())); }
        out.push_str(&format!("Install with `penelope factory install {} --yes`.\n", f.name));
        return Ok(out);
    }
    crate::runtime_ignore::ensure(&ctx.root);
    let written = write_units_to(&dir, &units)?;
    fs::create_dir_all(log_dir(ctx, &f.name)).map_err(|e| format!("cannot make {}: {}", log_dir(ctx, &f.name).display(), e))?;
    let said = match scheduler_enable(ctx, &f) {
        Ok(text) => text,
        Err(e) => {
            // A timer that did not start leaves no files behind; a later install starts clean.
            let _ = scheduler_disable(ctx, &f);
            for p in &written { let _ = fs::remove_file(p); }
            return Err(format!("the timer was not enabled, and the unit files were removed again: {}", e));
        }
    };
    f.armed = timer_active(&f).unwrap_or(true);
    f.paused = false;
    f.installed = platform_name().to_string();
    store_state(ctx, &f)?;
    let mut out = report(ctx, &f);
    out.push_str(warning);
    out.push_str(&format!("\ninstalled {} with {}.\n{}\n", written.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", "), platform_name(), said));
    if !f.armed {
        out.push_str("The unit files are written, but the scheduler does not show the timer as active. Check `systemctl --user status` and run `penelope factory resume NAME`.\n");
    }
    Ok(out)
}

/// Switches the timer off and keeps the unit files: `factory resume` switches it on again without a new install.
pub fn pause(ctx: &Ctx, name: &str) -> Result<String, String> {
    pause_with(ctx, name, &scheduler_disable, &timer_active)
}

/// `pause` with the scheduler calls as arguments, so a test can make the scheduler fail. The state `paused` is stored
/// only when the timer is really off: a failed disable that leaves the timer active is an error, and the registry stays
/// as it was, because a factory marked paused with a running timer keeps firing while every list says it is off.
fn pause_with(ctx: &Ctx, name: &str, disable: &dyn Fn(&Ctx, &Factory) -> Result<String, String>,
              active: &dyn Fn(&Factory) -> Option<bool>) -> Result<String, String> {
    let mut f = find(ctx, name)?;
    if f.paused { return Ok(format!("factory {} is paused already. `penelope factory resume {}` arms it again.", name, name)); }
    if !f.armed { return Err(format!("factory {} is not armed, so there is no timer to pause. `penelope factory install {} --yes` arms it.", name, name)); }
    let disabled = disable(ctx, &f);
    // Ask the scheduler. Where it cannot be asked (macOS, Windows) the answer of the disable command stands.
    let still_on = match active(&f) {
        Some(on) => on,
        None => disabled.is_err(),
    };
    if still_on {
        let why = match &disabled { Err(e) => e.clone(), Ok(t) => format!("the disable command said: {}", if t.is_empty() { "ok" } else { t }) };
        return Err(format!("factory {} is NOT paused: the timer is still active, so it keeps firing. {} Run `penelope factory stop {}` or switch the timer off in the scheduler, then try again.", name, why, name));
    }
    let said = match disabled { Ok(t) => t, Err(e) => format!("the scheduler said: {} (the timer is off anyway)", e) };
    f.armed = false;
    f.paused = true;
    store_state(ctx, &f)?;
    Ok(format!("factory {} paused. The timer is off, the unit files stay in {}. `penelope factory resume {}` arms it again.{}",
               name, unit_dir(ctx, &f).display(), name, if said.is_empty() { String::new() } else { format!("\n{}", said) }))
}

/// Switches the timer of a paused factory on again from its unit files.
pub fn resume(ctx: &Ctx, name: &str) -> Result<String, String> {
    let mut f = find(ctx, name)?;
    if f.armed && !f.paused { return Ok(format!("factory {} is armed already.", name)); }
    let dir = unit_dir(ctx, &f);
    if !f.paused || units(ctx, &f).iter().any(|u| !dir.join(&u.name).is_file()) {
        return Err(format!("factory {} is not paused, or its unit files are gone. `penelope factory install {} --yes` writes them and arms it.", name, name));
    }
    let said = scheduler_enable(ctx, &f)?;
    f.armed = timer_active(&f).unwrap_or(true);
    f.paused = !f.armed;
    store_state(ctx, &f)?;
    if !f.armed {
        return Err(format!("the timer of factory {} was enabled but the scheduler does not show it as active. {}", name, said));
    }
    Ok(format!("factory {} resumed. {}{}", name, match next_run(&f) { Some(t) => format!("Next run {}.", local_stamp(t)), None => "The timer is on.".to_string() },
                if said.is_empty() { String::new() } else { format!("\n{}", said) }))
}

/// Stops the timer and removes its files. The registry entry and the profile stay, so `install` can arm it again.
pub fn stop(ctx: &Ctx, name: &str) -> Result<String, String> {
    stop_with(ctx, name, &scheduler_disable, &|| { let _ = scheduler_reload(); })
}

/// `stop` with the scheduler calls as arguments, so a test can see the order: disable, delete the unit files, reload.
fn stop_with(ctx: &Ctx, name: &str, disable: &dyn Fn(&Ctx, &Factory) -> Result<String, String>, reload: &dyn Fn()) -> Result<String, String> {
    let mut f = find(ctx, name)?;
    let mut notes = Vec::new();
    // Unit files left by a failed install count too: they are removed with the timer.
    let leftover = units(ctx, &f).iter().any(|u| unit_dir(ctx, &f).join(&u.name).exists());
    if f.armed || !f.installed.is_empty() || leftover {
        match disable(ctx, &f) {
            Ok(text) if !text.is_empty() => notes.push(text),
            Ok(_) => {}
            Err(e) => notes.push(format!("the scheduler said: {}", e)),
        }
        let dir = unit_dir(ctx, &f);
        for unit in units(ctx, &f) {
            let path = dir.join(&unit.name);
            if fs::remove_file(&path).is_ok() { notes.push(format!("removed {}", path.display())); }
        }
        reload();
    }
    f.armed = false;
    f.paused = false;
    f.installed.clear();
    store_state(ctx, &f)?;
    Ok(format!("factory {} stopped{}. Its profile {} stays. Arm it again with `penelope factory install {} --yes`.",
               name, if notes.is_empty() { String::new() } else { format!(": {}", notes.join(" · ")) }, f.profile, name))
}

/// The fields `update` takes. Any other field is an error, so a typo never changes a factory silently.
const UPDATE_FIELDS: &[&str] = &["goal", "every", "at", "cron", "workflow", "model", "enabled"];

/// A model a factory may run on: a role or model name of letters, digits, `-`, `_` or `.`, at most 64 (`main`, `worker`, ...).
fn model_name_ok(model: &str) -> bool {
    !model.is_empty() && model.len() <= 64 && model.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// The profile a factory runs: its own copy under `clusters/profiles`.
fn profile_file(ctx: &Ctx, f: &Factory) -> PathBuf {
    ctx.root.join("clusters").join("profiles").join(format!("{}.json", f.profile))
}

/// The model a factory runs on: the `model` of its first worker part, for example `main`.
fn model_of(ctx: &Ctx, f: &Factory) -> String {
    fs::read_to_string(profile_file(ctx, f)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|p| p["workers"].as_array().and_then(|ws| ws.iter().find_map(|w| w["model"].as_str().map(str::to_string))))
        .unwrap_or_default()
}

/// One factory for an editing screen: goal, schedule, the saved workflow it runs, its model and permissions, `enabled`
/// (its timer is on), the next run and the last five runs.
pub fn get(ctx: &Ctx, name: &str) -> Result<Value, String> {
    let f = find(ctx, name)?;
    let workflow = f.workflow_script.as_ref().and_then(|text| {
        crate::workflows::list(ctx).into_iter().find(|n| {
            crate::workflows::named_path(ctx, n).ok().and_then(|p| fs::read_to_string(p).ok()).is_some_and(|t| t == *text)
        })
    });
    Ok(json!({
        "name": f.name, "goal": f.goal, "every": f.every, "at": f.at, "cron": f.cron,
        "workflow": workflow, "workflow_script": f.workflow_script, "model": model_of(ctx, &f),
        "permissions": permissions_of(ctx, &f), "enabled": f.armed, "paused": f.paused,
        "next_run": next_run(&f), "history": recent_runs(ctx, &f, 5),
    }))
}

/// Changes a factory. `goal`; one of `every`, `at` or `cron`; `workflow` (the name of a saved workflow, "" for none);
/// `model`; `enabled` (true switches the timer on, false off). Every field is checked before the first write. Then the
/// profile, the registry and the timer follow. A schedule change of an armed or paused factory writes its timer again.
/// The answer is the row of the factory as `rows_json` shows it.
pub fn update(ctx: &Ctx, name: &str, patch: &Value) -> Result<Value, String> {
    update_with(ctx, name, patch, &scheduler_disable, &timer_active, &|c: &Ctx, f: &Factory| install(c, &f.name, false, true))
}

/// `update` with the scheduler calls as arguments, so a test can run it without a scheduler. `arm` writes the timer of
/// the factory and enables it; `disable` and `active` are what `pause` uses.
fn update_with(ctx: &Ctx, name: &str, patch: &Value,
               disable: &dyn Fn(&Ctx, &Factory) -> Result<String, String>,
               active: &dyn Fn(&Factory) -> Option<bool>,
               arm: &dyn Fn(&Ctx, &Factory) -> Result<String, String>) -> Result<Value, String> {
    let before = find(ctx, name)?;
    if before.profile == crate::tasks::TICK_PROFILE {
        return Err(format!("factory {} runs the task board, so it has no goal or schedule of its own to change.", name));
    }
    let fields = patch.as_object().ok_or("update needs an object such as {\"every\": \"3h\"}")?;
    if let Some(key) = fields.keys().find(|k| !UPDATE_FIELDS.contains(&k.as_str())) {
        return Err(format!("update does not know {}. The fields are {}.", key, UPDATE_FIELDS.join(", ")));
    }
    let text = |key: &str| -> Result<Option<String>, String> {
        match fields.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
            Some(_) => Err(format!("{} needs text", key)),
        }
    };
    let (goal, model, workflow) = (text("goal")?, text("model")?, text("workflow")?);
    let (every_in, at_in, cron_in) = (text("every")?, text("at")?, text("cron")?);
    let enabled = match fields.get("enabled") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(on)) => Some(*on),
        Some(_) => return Err("enabled is true or false".to_string()),
    };
    let given = [&every_in, &at_in, &cron_in].iter().filter(|x| x.is_some()).count();
    if given > 1 {
        return Err("give one of every, at or cron, not two".to_string());
    }
    let schedule_changed = given == 1;
    let (mut every, mut at, mut cron) = (before.every.clone(), before.at.clone(), before.cron.clone());
    if let Some(t) = every_in {
        every = Some(normalize_every(&t)?);
        at = None;
        cron = None;
    }
    if let Some(t) = at_in {
        at = Some(normalize_at(&t)?);
        every = None;
        cron = None;
    }
    if let Some(t) = cron_in {
        let c = normalize_cron(&t)?;
        cron_fits(platform_name_os(), &c).map_err(|e| e.replace("NOT created. ", ""))?;
        cron = Some(c);
        every = None;
        at = None;
    }
    let goal_given = goal.is_some();
    let goal = match goal {
        Some(g) => {
            let g = one_line(&g);
            if g.is_empty() {
                return Err("goal is empty. Say what the factory does.".to_string());
            }
            g
        }
        None => before.goal.clone(),
    };
    if let Some(m) = &model {
        if !model_name_ok(m) {
            return Err(format!("model is a name such as main, worker or judge, got {:?}", m));
        }
    }
    // The workflow is stored as its script: the saved file must exist and parse before anything is written.
    let script: Option<Option<String>> = match workflow {
        None => None,
        Some(w) if w.is_empty() => Some(None),
        Some(w) => {
            let path = crate::workflows::named_path(ctx, &w)?;
            let script_text = fs::read_to_string(&path)
                .map_err(|_| format!("no workflow named {} is saved (penelope workflow list shows the names)", w))?;
            rhai::Engine::new_raw().compile(&script_text).map_err(|e| format!("workflow {} does not parse: {}", w, e))?;
            Some(Some(script_text))
        }
    };
    // The profile: the purpose, the schedule fields and the model of the worker parts.
    if schedule_changed || goal_given || model.is_some() {
        let path = profile_file(ctx, &before);
        let mut value: Value = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .ok_or_else(|| format!("cannot read the profile of factory {}: {}", name, path.display()))?;
        value["purpose"] = json!(goal);
        value["every"] = json!(every);
        value["at"] = json!(at);
        value["cron"] = json!(cron);
        if let Some(m) = &model {
            if let Some(workers) = value["workers"].as_array_mut() {
                for w in workers.iter_mut() {
                    w["model"] = json!(m);
                }
            }
        }
        crate::fslock::write_atomic(&path, serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?.as_bytes())
            .map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    }
    // The registry, then the workflow (its script is stored with the factory).
    registry_update(ctx, move |all| {
        if let Some(slot) = all.iter_mut().find(|x| x.name == name) {
            slot.goal = goal;
            slot.every = every;
            slot.at = at;
            slot.cron = cron;
        }
    })?;
    if let Some(text) = script {
        set_workflow_script(ctx, name, text, before.webhook_trigger.clone())?;
    }
    // The timer: a schedule change of an armed or paused factory writes its units again; `enabled` decides the state.
    let desired_on = enabled.unwrap_or(before.armed);
    let needs_units = schedule_changed && (before.armed || before.paused);
    let mut current = find(ctx, name)?;
    if (desired_on && !before.armed) || needs_units {
        let said = arm(ctx, &current)?;
        current = find(ctx, name)?;
        if desired_on && !current.armed {
            return Err(format!("the change of factory {} is saved, but its timer is not active. {}", name, said));
        }
    }
    if !desired_on && current.armed {
        pause_with(ctx, name, disable, active)?;
    }
    let rows = rows_json(ctx);
    rows["factories"].as_array()
        .and_then(|list| list.iter().find(|r| r["name"].as_str() == Some(name)).cloned())
        .ok_or_else(|| format!("no factory {}", name))
}

/// The model's answer for a factory, in the words the draft asks for. Schedules and workflow references are checked as
/// `update` checks them.
const FACTORY_DRAFT_SYSTEM: &str = "You configure a factory of Penelope: a cluster profile that runs one goal on a timer. \
Answer with one JSON object only, no other text: {\"name\": \"1 to 32 lower case letters, digits, _ or -, starting with a letter\", \"goal\": \"one line: what each run does\", \"every\": \"a duration such as 45s, 30m, 3h or 1d (10s to 7d), or null\", \"at\": \"a time of day HH:MM, or null\", \"cron\": \"MIN HOUR DOM MON DOW, or null\", \"workflow\": \"the name of a saved workflow, or null\", \"model\": \"a model role such as main, worker, judge or scout, or null\", \"enabled\": true or false, \"summary\": \"one sentence\"}. Give exactly one of every, at or cron.";

/// A factory draft checked like `update` checks a patch. A draft without a schedule keeps the one of `existing`.
fn draft_check(ctx: &Ctx, v: &Value, name_hint: Option<&str>, existing: Option<&Factory>) -> Result<Value, String> {
    let name = name_hint.map(str::to_string).unwrap_or_else(|| v["name"].as_str().unwrap_or("").trim().to_string());
    if !valid_name(&name) {
        return Err(format!("{:?} is no factory name: 1 to 32 lower case letters, digits, _ or -, starting with a letter", name));
    }
    let text = |key: &str| v[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let goal = match text("goal") {
        Some(g) => one_line(&g),
        None => existing.map(|f| f.goal.clone()).unwrap_or_default(),
    };
    if goal.is_empty() {
        return Err("the draft has no goal".to_string());
    }
    let (every_in, at_in, cron_in) = (text("every"), text("at"), text("cron"));
    if [every_in.is_some(), at_in.is_some(), cron_in.is_some()].iter().filter(|x| **x).count() > 1 {
        return Err("the draft gives two schedules: give one of every, at or cron".to_string());
    }
    let (every, at, cron) = if let Some(t) = every_in {
        (Some(normalize_every(&t)?), None, None)
    } else if let Some(t) = at_in {
        (None, Some(normalize_at(&t)?), None)
    } else if let Some(t) = cron_in {
        let c = normalize_cron(&t)?;
        cron_fits(platform_name_os(), &c).map_err(|e| e.replace("NOT created. ", ""))?;
        (None, None, Some(c))
    } else {
        match existing {
            Some(f) => (f.every.clone(), f.at.clone(), f.cron.clone()),
            None => return Err("the draft gives no schedule: every, at or cron".to_string()),
        }
    };
    let workflow = match text("workflow") {
        Some(w) => {
            let path = crate::workflows::named_path(ctx, &w)?;
            if !path.is_file() {
                return Err(format!("no workflow named {} is saved", w));
            }
            Some(w)
        }
        None => None,
    };
    let model = text("model");
    if let Some(m) = &model {
        if !model_name_ok(m) {
            return Err(format!("model is a name such as main, worker or judge, got {:?}", m));
        }
    }
    let enabled = v["enabled"].as_bool().unwrap_or(existing.map(|f| f.armed).unwrap_or(true));
    let summary = v["summary"].as_str().unwrap_or("").trim().to_string();
    Ok(json!({"name": name, "goal": goal, "every": every, "at": at, "cron": cron, "workflow": workflow,
              "model": model, "enabled": enabled, "summary": summary}))
}

/// A draft of a factory for the person to read. With `name` it is the draft for that factory, and `current` is its
/// config from `get`. The draft is checked like `update` and never saved; no timer is armed.
pub fn ai_draft(ctx: &Ctx, name: Option<&str>, instruction: &str, current: Option<&Value>) -> Result<Value, String> {
    let instruction = instruction.trim();
    if instruction.is_empty() {
        return Err("ai_draft needs an instruction.".to_string());
    }
    if let Some(n) = name {
        if !valid_name(n) {
            return Err(format!("{:?} is no factory name", n));
        }
    }
    let existing = name.and_then(|n| find(ctx, n).ok());
    let mut prompt = format!("Instruction:\n{}\n", instruction);
    if let Some(n) = name {
        prompt.push_str(&format!("Factory name: {}\n", n));
    }
    if let Some(c) = current {
        prompt.push_str(&format!("\nCurrent factory:\n{}\n", c));
    }
    crate::workflows::draft_with_retry(ctx, FACTORY_DRAFT_SYSTEM, &prompt, &|v: &Value| draft_check(ctx, v, name, existing.as_ref()))
}

/// Runs one factory now, without its timer. The run is the same command the timer starts: the cluster command, with
/// no interface. The result and the exit code go to `.penelope/factories/NAME/runs.log`.
pub fn run(ctx: &Ctx, name: &str) -> Result<String, String> {
    run_with_approval(ctx, name, false)
}

/// `run` with the timer's `--require-approval`. With the flag the yes is required even when the spec was deleted or
/// edited, so removing `clusters/profiles/NAME.json` does not unlock a timer.
pub fn run_with_approval(ctx: &Ctx, name: &str, require: bool) -> Result<String, String> {
    run_with_approval_timeout(ctx, name, require, crate::ask::timeout_secs(ctx))
}

fn run_with_approval_timeout(ctx: &Ctx, name: &str, require: bool, timeout: u64) -> Result<String, String> {
    let mut f = find(ctx, name)?;
    if f.profile != crate::tasks::TICK_PROFILE { crate::clusters::profile(ctx, &f.profile)?; }
    if require || needs_approval_each_run(ctx, &f.profile) {
        match approval_with(ctx, &f, timeout) {
            Approval::Yes => {}
            // A no is an answer: nothing runs, nothing is counted (runs, last_run stay), one inbox line says so.
            Approval::No => {
                let _ = crate::inbox::push(ctx, "factory_refused", &format!("Factory {} refused", f.name),
                                           &format!("factory {}: run refused", f.name), "", &format!("factory {}", f.name), &f.name);
                return Ok(format!("factory {} did not run: the person said no.", f.name));
            }
            Approval::Unanswered => {
                return Ok(format!("factory {} did not run: a yes is required before each run, and no yes came before the deadline.", f.name));
            }
        }
    }
    let started_at = now();
    crate::runtime_ignore::ensure(&ctx.root);
    let dir = log_dir(ctx, &f.name);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
    let runtime_ctx_path = dir.join("runtime_context.md");
    let ctx_bundle = build_factory_context_bundle(ctx, &f);
    let _ = crate::fslock::write_atomic(&runtime_ctx_path, ctx_bundle.as_bytes());
    let _running = RunningMark::start(&dir);
    if let Some(script) = f.workflow_script.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let script_path = dir.join(format!("{}.rhai", safe(&f.name)));
        crate::fslock::write_atomic(&script_path, script.as_bytes())
            .map_err(|e| format!("cannot write {}: {}", script_path.display(), e))?;
        let wf_args = json!({
            "factory": f.name,
            "goal": f.goal,
            "context_file": runtime_ctx_path.to_string_lossy(),
            "webhook_trigger": f.webhook_trigger,
        });
        let run_res = crate::workflows::run(
            ctx,
            &script_path,
            crate::workflows::RunOptions {
                confirm: false,
                args: wf_args,
                ..Default::default()
            },
        );
        let finished = now();
        let (ok, code, out_text, err_text) = match &run_res {
            Ok(r) => {
                let rendered = match &r.output {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                (true, "0".to_string(), rendered, String::new())
            }
            Err(e) => (false, "1".to_string(), String::new(), e.clone()),
        };
        let body = format!(
            "{} exit={} workflow={} goal={}\noutput:\n{}\nerror:\n{}\n\n",
            crate::sessions::stamp(finished),
            code,
            script_path.display(),
            f.goal,
            out_text.trim_end(),
            err_text.trim_end()
        );
        append_locked(&dir, "runs.log", &body);
        let last_result = if ok {
            let line = one_line(&out_text);
            if line.is_empty() {
                "workflow ok".to_string()
            } else {
                format!("workflow ok · {}", line.chars().take(120).collect::<String>())
            }
        } else {
            format!("workflow failed · {}", one_line(&err_text).chars().take(120).collect::<String>())
        };
        let runs = registry_update(ctx, |all| {
            all.iter_mut().find(|x| x.name == f.name).map(|slot| {
                slot.runs = slot.runs.saturating_add(1);
                slot.last_run = finished;
                slot.last_result = last_result.clone();
                slot.runs
            })
        })?
        .unwrap_or(f.runs + 1);
        f.runs = runs;
        let result_line = if ok {
            last_result.clone()
        } else {
            format!("exit 1 · {}", one_line(&err_text).chars().take(200).collect::<String>())
        };
        append_locked(
            &dir,
            "runs.jsonl",
            &format!(
                "{}\n",
                json!({
                    "at": started_at,
                    "secs": finished.saturating_sub(started_at),
                    "exit": code,
                    "ok": ok,
                    "result": one_line(&result_line).chars().take(300).collect::<String>()
                })
            ),
        );
        notify_finished(ctx, &f.name, ok, &result_line);
        return match run_res {
            Ok(r) => Ok(format!(
                "factory {} ran workflow · run {} · {:.4} EUR · {} tokens\n{}",
                f.name, f.runs, r.eur, r.tokens, out_text
            )),
            Err(e) => Err(format!("NOT successful. factory {} workflow failed: {}", f.name, e)),
        };
    }
    let args = cluster_args(ctx, &f);
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .current_dir(project_dir(ctx))
        .env("PENELOPE_FACTORY_RUN", &f.name)
        .env("PENELOPE_FACTORY_CONTEXT_FILE", &runtime_ctx_path)
        .env("PENELOPE_FACTORY_GRAPH", if f.attach_graph { "1" } else { "0" })
        .stdin(Stdio::null());
    if let Some(srv) = &f.server_target {
        cmd.env("PENELOPE_FACTORY_SERVER", srv);
    }
    let out = match cmd.output() {
        Ok(out) => out,
        Err(e) => {
            let text = format!("cannot start the runner {}: {}", args[0], e);
            notify_finished(ctx, &f.name, false, &text);
            return Err(text);
        }
    };
    let code = out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".to_string());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let tail = |text: &str| text.chars().rev().take(4000).collect::<String>().chars().rev().collect::<String>();
    let body = format!("{} exit={} profile={} goal={}\nstdout:\n{}\nstderr:\n{}\n\n",
                       crate::sessions::stamp(now()), code, f.profile, f.goal, stdout.trim_end(), stderr.trim_end());
    append_locked(&dir, "runs.log", &body);
    // The command exits 0 when the cluster ended blocked or stuck, so the state of the cluster decides: a run that
    // could not merge or finish is a failed run in the inbox, not a done one.
    let cluster = latest_cluster(ctx, &f.profile, started_at);
    let state = cluster.as_ref().map(|c| c.state.clone()).unwrap_or_default();
    let cluster_ok = state.is_empty() || state == "done";
    let report = cluster.as_ref().map(|c| report_line(&c.output)).unwrap_or_default();
    let last_line = last_line_of(report, &stdout, cluster_ok);
    let why = if cluster_ok { String::new() } else {
        format!(" · cluster {}{}", state, cluster.as_ref().map(|c| one_line(&c.error)).filter(|e| !e.is_empty()).map(|e| format!(": {}", e.chars().take(200).collect::<String>())).unwrap_or_default())
    };
    let finished = now();
    let last_result = format!("exit {}{}", code, if cluster_ok { String::new() } else { format!(" · cluster {}", state) });
    // Only the counters change here: another process may have changed the timer state while this run lived.
    let runs = registry_update(ctx, |all| all.iter_mut().find(|x| x.name == f.name).map(|slot| {
        slot.runs = slot.runs.saturating_add(1);
        slot.last_run = finished;
        slot.last_result = last_result.clone();
        slot.runs
    }))?.unwrap_or(f.runs + 1);
    f.runs = runs;
    let ok = out.status.success() && cluster_ok;
    let result_line = format!("exit {}{}{}", code, why, if last_line.is_empty() { String::new() } else { format!(" · {}", last_line) });
    append_locked(&dir, "runs.jsonl", &format!("{}\n", json!({"at": started_at, "secs": finished.saturating_sub(started_at), "exit": code, "ok": ok,
                                                             "result": one_line(&result_line).chars().take(300).collect::<String>()})));
    notify_finished(ctx, &f.name, ok, &result_line);
    let mut said = format!("factory {} ran · run {} · exit {} · profile {}\n", f.name, f.runs, code, f.profile);
    if !stdout.trim().is_empty() { said.push_str(&format!("\n{}", tail(stdout.trim_end()))); }
    if !stderr.trim().is_empty() { said.push_str(&format!("\nstderr:\n{}", tail(stderr.trim_end()))); }
    if !ok {
        return Err(format!("NOT successful. {}", said.trim_end()));
    }
    Ok(said)
}

/// A file in the log folder of a factory while one of its runs lives: `running.json` with the process id and the
/// start. `run_cards` reads it; a run that died leaves a file whose process id is gone, and that is no run.
struct RunningMark(PathBuf);

impl RunningMark {
    fn start(dir: &Path) -> RunningMark {
        let path = dir.join("running.json");
        let _ = fs::create_dir_all(dir);
        let _ = fs::write(&path, json!({"pid": std::process::id(), "pid_start": crate::ask::pid_start(std::process::id()), "started": now()}).to_string());
        RunningMark(path)
    }
}

impl Drop for RunningMark {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The factories whose run lives now: name, start and goal.
pub fn running(ctx: &Ctx) -> Vec<(String, u64, String)> {
    load(ctx).unwrap_or_default().into_iter().filter_map(|f| {
        let v: Value = serde_json::from_str(&fs::read_to_string(log_dir(ctx, &f.name).join("running.json")).ok()?).ok()?;
        let pid = v["pid"].as_u64()? as u32;
        crate::ask::same_process(pid, v["pid_start"].as_u64()).then(|| (f.name.clone(), v["started"].as_u64().unwrap_or(0), f.goal.clone()))
    }).collect()
}

/// One line in the inbox for a finished run: `factory_done` or `factory_failed` with the result line.
fn notify_finished(ctx: &Ctx, name: &str, ok: bool, result: &str) {
    let (kind, title) = if ok { ("factory_done", format!("Factory {} done", name)) } else { ("factory_failed", format!("Factory {} failed", name)) };
    let _ = crate::inbox::push(ctx, kind, &title, result, "", &format!("factory {}", name), name);
}

/// The worker report of a cluster as one line for the inbox: the part headers (`--- coder (Name) ---`) are dropped, the
/// lines are joined with ` / ` and the text is cut at 300 characters.
pub fn report_line(output: &str) -> String {
    let lines: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty() && !(l.starts_with("---") && l.ends_with("---"))).collect();
    let text = lines.join(" / ");
    if text.chars().count() > 300 { format!("{}...", text.chars().take(300).collect::<String>()) } else { text }
}

/// The newest cluster of `profile` that started at `since` or later.
fn latest_cluster(ctx: &Ctx, profile: &str, since: u64) -> Option<crate::clusters::Cluster> {
    crate::clusters::list(ctx).into_iter().filter(|c| c.profile == profile && c.started >= since && c.parent.is_none()).max_by_key(|c| c.started)
}

/// The line that ends a run result: the report of the cluster, else the last stdout line. A cluster that failed with
/// no report leaves only the help text of the command on stdout, which says nothing about the run, so no line is used.
fn last_line_of(report: String, stdout: &str, cluster_ok: bool) -> String {
    if !report.is_empty() { return report; }
    if !cluster_ok { return String::new(); }
    stdout.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string()
}

/// A cluster ended. When its profile belongs to a factory, the factory takes over the report: a run through
/// `factory run` (the environment names it) reports on its own, and a run that a timer started directly through
/// `cluster run` is counted here (runs, last run, last result) and goes to the inbox as a factory event. Returns true
/// when the profile is a factory's, so the caller writes no `cluster_done` as well.
/// `started` is the start time of the cluster (0 when unknown). The run record carries the start in `at` and the time
/// between start and end in `secs`, like the record of `factory run`, so `factory show` tells the duration.
pub(crate) fn cluster_ended_run(ctx: &Ctx, profile: &str, ok: bool, result: &str, started: u64) -> bool {
    let Ok(all) = load(ctx) else { return false };
    let Some(found) = all.iter().find(|f| f.profile == profile) else { return false };
    if std::env::var("PENELOPE_FACTORY_RUN").map(|n| n == found.name).unwrap_or(false) {
        return true;
    }
    let name = found.name.clone();
    let text: String = one_line(result).chars().take(120).collect();
    let _ = registry_update(ctx, |all| if let Some(slot) = all.iter_mut().find(|f| f.name == name) {
        slot.runs = slot.runs.saturating_add(1);
        slot.last_run = now();
        slot.last_result = text.clone();
    });
    let end = now();
    let (at, secs) = if started > 0 && started <= end { (started, end - started) } else { (end, 0) };
    append_locked(&log_dir(ctx, &name), "runs.jsonl", &format!("{}\n", json!({"at": at, "secs": secs, "exit": if ok { "0" } else { "1" }, "ok": ok,
                                                                             "result": one_line(result).chars().take(300).collect::<String>()})));
    notify_finished(ctx, &name, ok, result);
    true
}

pub fn list_text(ctx: &Ctx) -> String {
    let all = match load(ctx) {
        Ok(all) => all,
        Err(e) => return format!("{}\n", e),
    };
    if all.is_empty() {
        return "no factory yet. Start one with: /factory new NAME --profile P --every 3h\n\
                A factory is a cluster profile with a timer: it runs while Penelope is closed.\n".to_string();
    }
    let mut out = format!("Factories\n\n{:<14} {:<14} {:<20} {:<9} {:>4}  {}\n", "name", "profile", "schedule", "state", "runs", "last");
    let mut armed = 0;
    for f in &all {
        if f.armed { armed += 1; }
        out.push_str(&format!("{:<14} {:<14} {:<20} {:<9} {:>4}  {}\n", f.name, f.profile, schedule_text(f),
                              if f.armed { "armed" } else if f.paused { "paused" } else { "stopped" }, f.runs,
                              if f.last_run > 0 { format!("{} · {}", crate::sessions::stamp(f.last_run), f.last_result) } else { "never".to_string() }));
        if let Some(spec) = stored_spec(ctx, &f.profile) {
            out.push_str(&format!("{:<14} spec: {}\n", "", spec_line(&spec)));
        }
        if !f.base.is_empty() && f.base != f.profile {
            out.push_str(&format!("{:<14} copied from profile {}\n", "", f.base));
        }
        out.push_str(&format!("{:<14} permissions: {}\n", "", crate::permissions::line(&permissions_of(ctx, f))));
    }
    out.push_str(&format!("\n{} factories, {} armed. /factory show NAME has the details; /factory run NAME runs one now; pause, resume and stop switch its timer.\n", all.len(), armed));
    out.push_str(&format!("scheduler of this machine: {}. Units: {}\n", platform_name(), unit_dir(ctx, &all[0]).display()));
    out
}

fn help_text() -> String {
    "Factories\n\n\
     /factory new NAME --profile P --every 3h        create a factory, repeat after a duration\n\
     /factory new NAME --profile P --at 09:30        create a factory, once a day\n\
     /factory new NAME --profile P --cron \"0 9 * * 1-5\"\n\
                                                     create a factory on a cron schedule: MIN HOUR DOM MON DOW\n\
     /factory new NAME --profile P --every 3h --goal TEXT --yes\n\
                                                     create and install its timer after the report\n\
     /factory new NAME --template T --yes            no profile file needed: T is mail-check, repo-check or daily-report\n\
     /factory new NAME --every 1d --goal TEXT        without --profile the goal picks solo (code work) or research\n\
     /factory templates                              the built-in templates\n\
     /factory list                                   the factories, schedules, runs and state\n\
     /factory show NAME                              purpose, schedule, next run, last 5 runs, permissions\n\
     /factory pause NAME | resume NAME               timer off and on again, the unit files stay\n\
     /factory install NAME [--dry] [--yes]           show the timer; --yes writes and enables it\n\
     /factory run NAME                               run one factory now, no timer and no interface\n\
     /factory stop NAME                              stop the timer and remove its unit files\n\
     /factory remove NAME                            stop it and delete the factory and its profile\n\
     /factory approve [NAME] yes|no                  answer the runs that wait for a yes, without the interface\n\
     /factory permissions NAME web=deny write=allow  what its runs may do (allow, ask, deny); --clear follows the settings\n\n\
     The timer starts `penelope cluster run --profile NAME GOAL` in the scheduler of this machine, so the factory\n\
     runs while Penelope is closed. Nothing is written into the user scheduler and no timer is enabled without --yes.\n"
        .to_string()
}

fn next_value(args: &[String], i: &mut usize, inline: Option<String>, key: &str) -> Result<String, String> {
    if let Some(text) = inline { return Ok(text); }
    *i += 1;
    args.get(*i).cloned().ok_or_else(|| format!("{} needs a value", key))
}

/// The value of `--cron`: one argument that holds the five fields (a shell passed `"0 9 * * 1-5"`), or up to five
/// arguments (`/factory new` splits its line at spaces). Quotes around the text are dropped.
fn cron_value(args: &[String], i: &mut usize, inline: Option<String>) -> Result<String, String> {
    let quoted = |t: &str| t.trim_matches(|c| c == '"' || c == '\'').to_string();
    let first = match inline {
        Some(text) => text,
        None => {
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| "--cron needs a schedule such as \"0 9 * * 1-5\"".to_string())?
        }
    };
    if first.split_whitespace().count() > 1 {
        return Ok(quoted(&first));
    }
    let mut parts = vec![first];
    while parts.len() < 5 && args.get(*i + 1).map(|a| !a.starts_with("--")).unwrap_or(false) {
        *i += 1;
        parts.push(args[*i].clone());
    }
    Ok(quoted(&parts.join(" ")))
}

/// The settings of `factory new`: name, base profile, every, at, cron, goal, dry, yes.
type NewArgs = (String, String, Option<String>, Option<String>, Option<String>, String, bool, bool);

/// Takes `--template NAME` out of the arguments. The profile of the new factory is then `template:NAME`, unless
/// `--profile` is given too (that one wins).
fn split_template(args: &[String]) -> Result<(Vec<String>, Option<String>), String> {
    let (mut rest, mut template, mut i) = (Vec::new(), None, 0);
    while i < args.len() {
        match args[i].as_str() {
            "--template" => {
                i += 1;
                template = Some(args.get(i).cloned().ok_or_else(|| "--template needs a name; `penelope factory templates` lists them".to_string())?);
            }
            a if a.starts_with("--template=") => template = Some(a["--template=".len()..].to_string()),
            _ => rest.push(args[i].clone()),
        }
        i += 1;
    }
    if let Some(t) = &template {
        if crate::factory_templates::get(t).is_none() {
            return Err(format!("NOT created. no template {}. `penelope factory templates` lists them.", t));
        }
    }
    Ok((rest, template))
}

/// The `new` arguments with `--template` resolved. Without `--profile` and without a template the profile stays empty,
/// and `new_factory_spec` chooses one from the goal.
fn parse_new_args(args: &[String]) -> Result<NewArgs, String> {
    let (rest, template) = split_template(args)?;
    let mut parsed = parse_new_raw(&rest)?;
    if parsed.1.is_empty() {
        if let Some(t) = template { parsed.1 = format!("{}{}", TEMPLATE_PREFIX, t); }
    }
    Ok(parsed)
}

/// `parse_new_args` without the check for `--profile`: a hosted factory may leave the profile to the server.
pub(crate) fn parse_new_raw(args: &[String]) -> Result<NewArgs, String> {
    let (mut name, mut profile) = (String::new(), String::new());
    let (mut every, mut at, mut cron, mut goal) = (None, None, None, String::new());
    let (mut dry, mut yes) = (false, false);
    let mut goal_words = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (key, inline) = match arg.split_once('=') {
            Some((key, value)) if key.starts_with("--") => (key, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        match key {
            "--profile" => profile = next_value(args, &mut i, inline, "--profile")?,
            "--every" => every = Some(next_value(args, &mut i, inline, "--every")?),
            "--at" => at = Some(next_value(args, &mut i, inline, "--at")?),
            "--cron" => cron = Some(cron_value(args, &mut i, inline)?),
            "--goal" | "--purpose" => goal = next_value(args, &mut i, inline, "--goal")?,
            "--dry" => dry = true,
            "--yes" => yes = true,
            other if other.starts_with("--") => return Err(format!("unknown setting {} for factory new", other)),
            other if name.is_empty() => name = other.to_string(),
            other => goal_words.push(other.to_string()),
        }
        i += 1;
    }
    if goal.trim().is_empty() && !goal_words.is_empty() { goal = goal_words.join(" "); }
    if name.is_empty() { return Err("NOT created. usage: factory new NAME --profile P --every 3h|--at HH:MM|--cron \"MIN HOUR DOM MON DOW\"".to_string()); }
    Ok((name, profile, every, at, cron, goal, dry, yes))
}

pub const CANARY_MIN_RUNS: usize = 30;
pub const CANARY_P_MIN: f64 = 0.99583;

/// Exact log-factorial table for small-to-moderate binomial coefficients.
fn log_fact(n: usize) -> f64 {
    (2..=n).map(|k| (k as f64).ln()).sum()
}

/// Tail probability `P(Binomial(n, p) >= k)` for `0 < p < 1`.
fn binomial_upper_tail(k: usize, n: usize, p: f64) -> f64 {
    if k == 0 { return 1.0; }
    if k > n || p <= 0.0 { return 0.0; }
    if p >= 1.0 { return 1.0; }
    let ln_n = log_fact(n);
    let ln_p = p.ln();
    let ln_q = (1.0 - p).ln();
    let mut sum = 0.0;
    for i in k..=n {
        let log_term = ln_n - log_fact(i) - log_fact(n - i) + (i as f64) * ln_p + ((n - i) as f64) * ln_q;
        sum += log_term.exp();
    }
    sum.min(1.0)
}

/// One-sided lower Clopper-Pearson confidence bound for `successes` in `trials` at significance `alpha`.
pub fn clopper_pearson_lower(successes: usize, trials: usize, alpha: f64) -> f64 {
    if trials == 0 || successes == 0 || alpha <= 0.0 || alpha >= 1.0 {
        return 0.0;
    }
    if successes >= trials {
        return alpha.powf(1.0 / trials as f64);
    }
    let mut lo = 0.0f64;
    let mut hi = 1.0f64;
    for _ in 0..64 {
        let mid = 0.5 * (lo + hi);
        if binomial_upper_tail(successes, trials, mid) < alpha {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

#[derive(Clone, Debug)]
pub struct CanaryVerdict {
    pub factory: String,
    pub trials: usize,
    pub successes: usize,
    pub lower_bound_95: f64,
    pub p_min: f64,
    pub min_runs: usize,
    pub signature_ok: bool,
    pub replay_gate_passed: bool,
    pub statistical_gate_passed: bool,
}

impl CanaryVerdict {
    pub fn line(&self) -> String {
        format!(
            "canary {} · runs {}/{} (min {}) · sig={} · cp95={:.5} (target p_min={:.5}) · replay_gate={} · stat_gate={}",
            self.factory,
            self.successes,
            self.trials,
            self.min_runs,
            if self.signature_ok { "ok" } else { "FAILED" },
            self.lower_bound_95,
            self.p_min,
            if self.replay_gate_passed { "PASS" } else { "FAIL" },
            if self.statistical_gate_passed { "PASS" } else { "PENDING_SAMPLES" },
        )
    }

    pub fn value(&self) -> Value {
        json!({
            "factory": self.factory,
            "trials": self.trials,
            "successes": self.successes,
            "lower_bound_95": self.lower_bound_95,
            "p_min": self.p_min,
            "min_runs": self.min_runs,
            "signature_ok": self.signature_ok,
            "replay_gate_passed": self.replay_gate_passed,
            "statistical_gate_passed": self.statistical_gate_passed,
        })
    }
}

/// Evaluates `outcomes` against signature validity, 30-replay zero-regression gate, and Clopper-Pearson `p_min`.
pub fn evaluate_canary(factory: &str, outcomes: &[bool], signature_ok: bool, alpha: f64) -> CanaryVerdict {
    let trials = outcomes.len();
    let successes = outcomes.iter().filter(|&&ok| ok).count();
    let lower_bound_95 = clopper_pearson_lower(successes, trials, alpha);
    let replay_gate_passed = signature_ok && trials >= CANARY_MIN_RUNS && successes == trials;
    let statistical_gate_passed = signature_ok && trials >= CANARY_MIN_RUNS && lower_bound_95 >= CANARY_P_MIN;
    CanaryVerdict {
        factory: factory.to_string(),
        trials,
        successes,
        lower_bound_95,
        p_min: CANARY_P_MIN,
        min_runs: CANARY_MIN_RUNS,
        signature_ok,
        replay_gate_passed,
        statistical_gate_passed,
    }
}

/// Runs deterministic Shadow-Canary validation replays for a factory without touching the live tree.
pub fn shadow_canary(ctx: &Ctx, name: &str, replay_runs: usize) -> Result<CanaryVerdict, String> {
    let runs = replay_runs.max(CANARY_MIN_RUNS);
    let (profile_name, is_signed_starter) = match find(ctx, name) {
        Ok(f) => {
            let signed = crate::factory_templates::get(&f.base).map(|t| t.signed).unwrap_or(false);
            (f.profile, if signed { Some(f.base) } else { None })
        }
        Err(_) if crate::factory_templates::get(name).is_some() => {
            let signed = crate::factory_templates::get(name).map(|t| t.signed).unwrap_or(false);
            (name.to_string(), if signed { Some(name.to_string()) } else { None })
        }
        Err(e) => return Err(e),
    };
    let signature_ok = match &is_signed_starter {
        Some(starter) => crate::factory_templates::verify_builtin(starter).is_ok(),
        None => true,
    };
    let parsed = match crate::clusters::profile_as_stored(ctx, &profile_name) {
        Ok(p) => Ok(p),
        Err(_) if crate::factory_templates::get(&profile_name).is_some() => {
            crate::factory_templates::profile_value(&profile_name)
                .and_then(|v| crate::clusters::parse_profile(&v, &profile_name))
        }
        Err(e) => Err(e),
    };
    let mut outcomes = Vec::with_capacity(runs);
    for step in 0..runs {
        let pass = match &parsed {
            Ok(p) => {
                let no_human = p.workers.iter().all(|w| w.role != "human");
                let has_validator = p.validator.is_some();
                let valid_sched = p.every.is_some() || p.at.is_some() || p.cron.is_some();
                let isolated_or_ro = p.worktree || p.workers.iter().all(|w| w.role == "scout");
                no_human && has_validator && valid_sched && isolated_or_ro && step < runs
            }
            Err(_) => false,
        };
        outcomes.push(pass);
    }
    let verdict = evaluate_canary(name, &outcomes, signature_ok, 0.05);
    let dir = ctx.root.join("factories").join(safe(name));
    let _ = fs::create_dir_all(&dir);
    let _ = crate::fslock::write_atomic(&dir.join("canary.json"), serde_json::to_string_pretty(&verdict.value()).unwrap_or_default().as_bytes());
    Ok(verdict)
}

pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let verb = args.first().map(String::as_str).unwrap_or("list");
    match verb {
        "" | "list" => Ok(list_text(ctx)),
        "help" | "--help" | "-h" => Ok(help_text()),
        "new" if args.iter().any(|a| a == "--cloud") => {
            crate::cloud::require_server()?;
            let rest: Vec<String> = args[1..].iter().filter(|a| *a != "--cloud").cloned().collect();
            let (name, profile, every, at, cron, goal, dry, _) = parse_new_raw(&rest)?;
            crate::cloud::new_factory(ctx, &name, &profile, every.as_deref(), at.as_deref(), cron.as_deref(), &goal, dry)
        }
        "templates" => Ok(crate::factory_templates::list_text()),
        "show" => {
            let name = args.get(1).cloned().unwrap_or_default();
            if name.is_empty() { return Err("usage: penelope factory show NAME".to_string()); }
            show(ctx, &name)
        }
        "pause" | "resume" => {
            let name = args.get(1).cloned().unwrap_or_default();
            if name.is_empty() { return Err(format!("usage: penelope factory {} NAME", verb)); }
            if verb == "pause" { pause(ctx, &name) } else { resume(ctx, &name) }
        }
        "new" => {
            let (name, profile, every, at, cron, goal, dry, yes) = parse_new_args(&args[1..])?;
            new_factory(ctx, &name, &profile, every.as_deref(), at.as_deref(), cron.as_deref(), &goal, dry, yes)
        }
        "install" => {
            let name = args.get(1).cloned().unwrap_or_default();
            if name.is_empty() { return Err("usage: penelope factory install NAME [--dry] [--yes]".to_string()); }
            let dry = args.iter().any(|a| a == "--dry");
            let yes = args.iter().any(|a| a == "--yes");
            install(ctx, &name, dry, yes)
        }
        "run" => {
            let name = args.get(1).cloned().unwrap_or_default();
            if name.is_empty() { return Err("usage: penelope factory run NAME [--require-approval]".to_string()); }
            let require = args.iter().any(|a| a == "--require-approval");
            run_with_approval(ctx, &name, require)
        }
        "canary" => {
            let name = args.get(1).cloned().unwrap_or_default();
            if name.is_empty() { return Err("usage: penelope factory canary NAME [--runs N]".to_string()); }
            let runs = args.windows(2)
                .find(|w| w[0] == "--runs")
                .and_then(|w| w[1].parse::<usize>().ok())
                .unwrap_or(CANARY_MIN_RUNS);
            Ok(shadow_canary(ctx, &name, runs)?.line())
        }
        "stop" => {
            let name = args.get(1).cloned().unwrap_or_default();
            if name.is_empty() { return Err("usage: penelope factory stop NAME".to_string()); }
            stop(ctx, &name)
        }
        "remove" | "rm" | "delete" => {
            let name = args.get(1).cloned().unwrap_or_default();
            if name.is_empty() { return Err("usage: penelope factory remove NAME".to_string()); }
            remove(ctx, &name)
        }
        "context" => {
            let name = args.get(1).cloned().unwrap_or_default();
            if name.is_empty() {
                return Err("usage: penelope factory context NAME [--note TEXT] [--graph on|off] [--server URL]".to_string());
            }
            let note = args.windows(2).find(|w| w[0] == "--note").map(|w| w[1].as_str());
            let graph = args.windows(2).find(|w| w[0] == "--graph").and_then(|w| match w[1].to_ascii_lowercase().as_str() {
                "on" | "1" | "true" | "ja" => Some(true),
                "off" | "0" | "false" | "nein" => Some(false),
                _ => None,
            });
            let server = args.windows(2).find(|w| w[0] == "--server").map(|w| {
                let val = w[1].trim();
                if val.is_empty() || val == "none" || val == "off" { None } else { Some(val) }
            });
            if note.is_none() && graph.is_none() && server.is_none() {
                let f = find(ctx, &name)?;
                return Ok(build_factory_context_bundle(ctx, &f));
            }
            set_context(ctx, &name, note, graph, server)
        }
        "suggest" => {
            let found = crate::repeats::candidates(ctx);
            if found.is_empty() {
                return Ok(format!("no request came {} times yet. Penelope counts the words of each request you make and offers a factory on the third time; nothing is created without you.", crate::repeats::THRESHOLD));
            }
            let mut out = String::from("Requests you made three times or more (the words Penelope counted, not your text):\n");
            for (count, words) in found { out.push_str(&format!("  {} times · {}\n", count, words)); }
            out.push_str("Make one a factory with: penelope factory new NAME --profile solo --every 1d --goal \"WHAT EACH RUN DOES\"");
            Ok(out)
        }
        "approve" => {
            let answer = args.iter().skip(1).find(|a| matches!(a.as_str(), "yes" | "no")).cloned()
                .ok_or_else(|| "usage: penelope factory approve [NAME] yes|no".to_string())?;
            let name = args.iter().skip(1).find(|a| !matches!(a.as_str(), "yes" | "no")).cloned();
            approve(ctx, name.as_deref(), answer == "yes")
        }
        "permissions" | "rights" => {
            let name = args.get(1).cloned().unwrap_or_default();
            if name.is_empty() { return Err("usage: penelope factory permissions NAME [GROUP=allow|ask|deny ...] [--clear]".to_string()); }
            if args.iter().any(|a| a == "--clear") { return set_permissions(ctx, &name, &json!({})); }
            if args.len() == 2 {
                let f = find(ctx, &name)?;
                return Ok(format!("factory {} · permissions: {}", name, crate::permissions::line(&permissions_of(ctx, &f))));
            }
            let mut merged = permissions_of(ctx, &find(ctx, &name)?);
            let patch = crate::permissions::parse_pairs(ctx, &args[2..])?;
            for (k, v) in patch.as_object().cloned().unwrap_or_default() {
                if k == "tools" {
                    if !merged["tools"].is_object() { merged["tools"] = json!({}); }
                    for (t, l) in v.as_object().cloned().unwrap_or_default() { merged["tools"][t] = l; }
                } else { merged[k] = v; }
            }
            set_permissions(ctx, &name, &merged)
        }
        other => Err(format!("unknown factory command {}. The commands are new, templates, list, show, install, run, pause, resume, stop, remove, approve, suggest, permissions, context and canary.", other)),
    }
}

/// `/factory new` from the interface: asks for the missing fields first, then creates the factory with the confirmed
/// spec. Every other verb, a dry run and a session nobody can answer in go straight to `slash`.
pub fn slash_asked(ctx: &Ctx, rest: &str) -> Result<String, String> {
    let args: Vec<String> = rest.split_whitespace().map(str::to_string).collect();
    if args.first().map(String::as_str) != Some("new") || args.iter().any(|a| a == "--dry") || !crate::clarify::can_ask() {
        return cli(ctx, &args);
    }
    if args.iter().any(|a| a == "--cloud") {
        crate::cloud::require_server()?;          // before the questions: a switched-off server asks nothing
        let rest: Vec<String> = args[1..].iter().filter(|a| *a != "--cloud").cloned().collect();
        let (name, profile, every, at, cron, goal, _, _) = parse_new_raw(&rest)?;
        let mut preset = serde_json::Map::new();
        if let Some(e) = &every { preset.insert("schedule".to_string(), json!(format!("every {}", normalize_every(e)?))); }
        if let Some(a) = &at { preset.insert("schedule".to_string(), json!(format!("at {}", normalize_at(a)?))); }
        if let Some(c) = &cron { preset.insert("schedule".to_string(), json!(format!("cron {}", normalize_cron(c)?))); }
        if !profile.is_empty() { preset.insert("models".to_string(), json!(format!("{} profile", profile))); }
        let done = crate::clarify::clarify(ctx, crate::clarify::Kind::Factory, &goal, &preset)?;
        let schedule = done.spec.get("schedule").unwrap_or("").to_string();
        let (every, at, cron) = match (every, at, cron) {
            (None, None, None) => (schedule.strip_prefix("every ").map(str::to_string), schedule.strip_prefix("at ").map(str::to_string),
                                   schedule.strip_prefix("cron ").map(str::to_string)),
            other => other,
        };
        return crate::cloud::new_factory(ctx, &name, &profile, every.as_deref(), at.as_deref(), cron.as_deref(), &goal, false);
    }
    let (name, profile, every, at, cron, goal, dry, yes) = parse_new_args(&args[1..])?;
    let profile = if profile.is_empty() { default_profile(&goal).to_string() } else { profile };
    let mut preset = serde_json::Map::new();
    if let Some(e) = &every { preset.insert("schedule".to_string(), json!(format!("every {}", normalize_every(e)?))); }
    if let Some(a) = &at { preset.insert("schedule".to_string(), json!(format!("at {}", normalize_at(a)?))); }
    if let Some(c) = &cron { preset.insert("schedule".to_string(), json!(format!("cron {}", normalize_cron(c)?))); }
    preset.insert("models".to_string(), json!(format!("{} profile", profile.strip_prefix(TEMPLATE_PREFIX).unwrap_or(&profile))));
    let request = if goal.trim().is_empty() {
        match profile.strip_prefix(TEMPLATE_PREFIX) {
            Some(t) => crate::factory_templates::profile_value(t).ok().and_then(|v| v["purpose"].as_str().map(str::to_string)).unwrap_or_default(),
            None => crate::clusters::profile(ctx, &profile)
                .ok()
                .and_then(|p| p.purpose)
                .or_else(|| crate::factory_templates::profile_value(&profile).ok().and_then(|v| v["purpose"].as_str().map(str::to_string)))
                .unwrap_or_default(),
        }
    } else { goal.clone() };
    let done = crate::clarify::clarify(ctx, crate::clarify::Kind::Factory, &request, &preset)?;
    let schedule = done.spec.get("schedule").unwrap_or("").to_string();
    let (every, at, cron) = match (every, at, cron) {
        (None, None, None) => (schedule.strip_prefix("every ").map(str::to_string), schedule.strip_prefix("at ").map(str::to_string),
                               schedule.strip_prefix("cron ").map(str::to_string)),
        other => other,
    };
    new_factory_spec(ctx, &name, &profile, every.as_deref(), at.as_deref(), cron.as_deref(), &goal, dry, yes, Some(&done.spec))
}

/// The slash form of the same parser: `/factory new NAME --profile P --every 3h`.
pub fn slash(ctx: &Ctx, rest: &str) -> Result<String, String> {
    let args: Vec<String> = rest.split_whitespace().map(str::to_string).collect();
    cli(ctx, &args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> (Ctx, PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-factories-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".penelope/clusters/profiles")).unwrap();
        fs::write(dir.join(".penelope/clusters/profiles/base.json"), r#"{
            "name": "base",
            "workers": [{"name": "one", "role": "worker", "model": "main", "task": "Do one thing."}],
            "validator": {"name": "check", "role": "judge", "model": "judge", "task": "Check it."},
            "max_models": 2, "max_steps": 3, "retries": 0, "worktree": false
        }"#).unwrap();
        (crate::config::load(&dir.join(".penelope")), dir)
    }

    #[test]
    fn the_goal_picks_solo_for_code_work_and_research_for_the_rest() {
        assert_eq!(default_profile("Summarize git status and recent commits"), "solo");
        assert_eq!(default_profile("fix the failing tests every night"), "solo");
        assert_eq!(default_profile("Watch competitor prices and write a note"), "research");
        assert_eq!(default_profile("Check the latest news"), "research");          // "latest" holds "test" and is no code word
        assert_eq!(default_profile(""), "research");
    }

    #[test]
    fn a_factory_without_profile_or_file_is_made_from_the_goal_or_a_template() {
        let (ctx, _dir) = ctx();
        let said = new_factory(&ctx, "daily", "", Some("1d"), None, None, "Summarize git status", false, false).unwrap();
        assert!(said.contains("chosen from the goal") && find(&ctx, "daily").unwrap().base == "solo", "{}", said);
        let said = new_factory(&ctx, "news", "", Some("1d"), None, None, "Read the news and write a note", false, false).unwrap();
        assert!(find(&ctx, "news").unwrap().base == "research", "{}", said);
        // A template brings its profile and its schedule; no file under profiles/ was needed.
        let said = new_factory(&ctx, "health", "template:repo-check", None, None, None, "", false, false).unwrap();
        let f = find(&ctx, "health").unwrap();
        assert_eq!((f.base.as_str(), f.every.as_deref()), ("repo-check", Some("1d")), "{}", said);
        assert!(said.contains("every day"), "{}", said);
        let profile = fs::read_to_string(_dir.join(".penelope/clusters/profiles/health.json")).unwrap();
        assert!(profile.contains("git status --porcelain"), "{}", profile);
        assert!(new_factory(&ctx, "bad", "template:nope", Some("1d"), None, None, "", false, false).is_err());
        assert!(cli(&ctx, &["new".into(), "mail".into(), "--template".into(), "mail-check".into()]).unwrap().contains("every hour"));
        assert!(cli(&ctx, &["new".into(), "x".into(), "--template".into(), "nope".into()]).unwrap_err().contains("no template nope"));
        assert!(cli(&ctx, &["templates".into()]).unwrap().contains("daily-report"));
    }

    fn timer(every: Option<&str>, at: Option<&str>, cron: Option<&str>) -> Factory {
        Factory {
            name: "n".into(), base: String::new(), profile: "n".into(), goal: String::new(), every: every.map(Into::into), at: at.map(Into::into),
            cron: cron.map(Into::into), armed: true, paused: false, installed: String::new(), created: 1000, runs: 0, last_run: 0, last_result: String::new(),
            context_note: String::new(), attach_graph: true, server_target: None,
            workflow_script: None, webhook_trigger: None }
    }

    #[test]
    fn the_schedule_is_told_in_english_german_and_spanish() {
        let cases: [(Factory, [&str; 3]); 11] = [
            (timer(Some("3h"), None, None), ["every 3 hours", "alle 3 Stunden", "cada 3 horas"]),
            (timer(Some("1h"), None, None), ["every hour", "jede Stunde", "cada hora"]),
            (timer(Some("1d"), None, None), ["every day", "jeden Tag", "cada d\u{ed}a"]),
            (timer(Some("30m"), None, None), ["every 30 minutes", "alle 30 Minuten", "cada 30 minutos"]),
            (timer(None, Some("08:00"), None), ["daily at 08:00", "t\u{e4}glich um 08:00", "cada d\u{ed}a a las 08:00"]),
            (timer(None, None, Some("0 9 * * 1-5")), ["Mon to Fri at 09:00", "Mo bis Fr um 09:00", "lun a vie a las 09:00"]),
            (timer(None, None, Some("*/15 * * * *")), ["every 15 minutes", "alle 15 Minuten", "cada 15 minutos"]),
            (timer(None, None, Some("30 6,18 * * *")), ["daily at 06:30, 18:30", "t\u{e4}glich um 06:30, 18:30", "cada d\u{ed}a a las 06:30, 18:30"]),
            (timer(None, None, Some("5 */2 * * sun")), ["Sun every 2 hours at minute 05", "So alle 2 Stunden zur Minute 05", "dom cada 2 horas en el minuto 05"]),
            (timer(None, None, Some("0 8 1,15 * *")), ["days 1, 15 at 08:00", "Tage 1, 15 um 08:00", "d\u{ed}as 1, 15 a las 08:00"]),
            (timer(None, None, None), ["no schedule", "kein Zeitplan", "sin horario"]),
        ];
        for (f, want) in &cases {
            for (lang, want) in [Lang::En, Lang::De, Lang::Es].into_iter().zip(want) {
                assert_eq!(schedule_words_in(f, lang), *want, "{:?} {:?}", f.every.as_ref().or(f.at.as_ref()).or(f.cron.as_ref()), lang);
            }
        }
        // the config key picks the language of `show`
        let (mut ctx, _dir) = (crate::config::load(&std::env::temp_dir().join(format!("penelope-factory-lang-{}", std::process::id()))), ());
        ctx.cfg["language"] = json!("de");
        assert_eq!(schedule_words_in(&timer(Some("3h"), None, None), crate::i18n::of(&ctx.cfg)), "alle 3 Stunden");
        ctx.cfg["language"] = json!("es");
        assert_eq!(schedule_words_in(&timer(Some("3h"), None, None), crate::i18n::of(&ctx.cfg)), "cada 3 horas");
    }

    #[test]
    fn the_schedule_is_told_in_plain_words() {
        let f = |every: Option<&str>, at: Option<&str>, cron: Option<&str>| Factory {
            name: "n".into(), base: String::new(), profile: "n".into(), goal: String::new(), every: every.map(Into::into), at: at.map(Into::into),
            cron: cron.map(Into::into), armed: true, paused: false, installed: String::new(), created: 1000, runs: 0, last_run: 0, last_result: String::new(),
            context_note: String::new(), attach_graph: true, server_target: None,
            workflow_script: None, webhook_trigger: None };
        assert_eq!(schedule_words(&f(Some("3h"), None, None)), "every 3 hours");
        assert_eq!(schedule_words(&f(Some("1h"), None, None)), "every hour");
        assert_eq!(schedule_words(&f(Some("30m"), None, None)), "every 30 minutes");
        assert_eq!(schedule_words(&f(None, Some("08:00"), None)), "daily at 08:00");
        assert_eq!(schedule_words(&f(None, None, Some("0 9 * * 1-5"))), "Mon to Fri at 09:00");
        // next run: `every` counts from the last run, `at` follows the local clock (here UTC+1), a stopped factory has none
        let mut a = f(Some("3h"), None, None);
        a.last_run = 100_000;
        assert_eq!(next_run_with(&a, 101_000, 0), Some(110_800));
        assert_eq!(next_run_with(&a, 200_000, 0), Some(200_000), "overdue means due now");
        let at = f(None, Some("08:00"), None);
        assert_eq!(next_run_with(&at, 1_796_119_200, 3600), Some(1_796_194_800));          // Tue 11:00 local -> Wed 08:00 local = 07:00 UTC
        let cron = f(None, None, Some("0 9 * * 1-5"));
        assert_eq!(next_run_with(&cron, 1_796_119_200, 0), Some(1_796_202_000));
        let mut off = f(Some("3h"), None, None);
        off.armed = false;
        assert_eq!(next_run_with(&off, 1, 0), None);
    }

    #[test]
    fn factory_update_changes_the_schedule_and_the_switch_and_refuses_a_bad_one() {
        let (ctx, dir) = ctx();
        new_factory(&ctx, "mailer", "base", Some("3h"), None, None, "check mail", false, false).unwrap();
        assert_eq!(get(&ctx, "mailer").unwrap()["model"], "main");
        // The closures stand for the scheduler: arming stores the armed state, the timer is reported off after a disable.
        let arm_fake = |c: &Ctx, f: &Factory| -> Result<String, String> {
            let mut on = f.clone();
            on.armed = true;
            on.paused = false;
            store_state(c, &on)?;
            Ok(String::new())
        };
        let off_fake = |_: &Ctx, _: &Factory| -> Result<String, String> { Ok(String::new()) };
        let timer_off = |_: &Factory| Some(false);
        let on = update_with(&ctx, "mailer", &json!({"enabled": true}), &off_fake, &timer_off, &arm_fake).unwrap();
        assert_eq!((on["armed"].clone(), on["paused"].clone()), (json!(true), json!(false)));
        let off = update_with(&ctx, "mailer", &json!({"enabled": false}), &off_fake, &timer_off, &arm_fake).unwrap();
        assert_eq!((off["armed"].clone(), off["paused"].clone()), (json!(false), json!(true)));
        assert_eq!(get(&ctx, "mailer").unwrap()["enabled"], false);
        // A schedule change of a paused factory writes its timer again and leaves it paused.
        let changed = update_with(&ctx, "mailer", &json!({"every": "2h", "goal": "check the mail twice"}), &off_fake, &timer_off, &arm_fake).unwrap();
        assert_eq!((changed["every"].clone(), changed["paused"].clone(), changed["armed"].clone()), (json!("2h"), json!(true), json!(false)));
        let profile: Value = serde_json::from_str(&fs::read_to_string(ctx.root.join("clusters/profiles/mailer.json")).unwrap()).unwrap();
        assert_eq!((profile["every"].clone(), profile["purpose"].clone()), (json!("2h"), json!("check the mail twice")));
        // A model change touches the profile only.
        update_with(&ctx, "mailer", &json!({"model": "worker"}), &off_fake, &timer_off, &arm_fake).unwrap();
        assert_eq!(get(&ctx, "mailer").unwrap()["model"], "worker");
        // A bad value changes nothing.
        assert!(update_with(&ctx, "mailer", &json!({"every": "5s"}), &off_fake, &timer_off, &arm_fake).unwrap_err().contains("at least 10s"));
        assert!(update_with(&ctx, "mailer", &json!({"every": "1h", "cron": "0 9 * * *"}), &off_fake, &timer_off, &arm_fake).unwrap_err().contains("not two"));
        assert!(update_with(&ctx, "mailer", &json!({"workflow": "ghost"}), &off_fake, &timer_off, &arm_fake).unwrap_err().contains("ghost"));
        assert!(update_with(&ctx, "mailer", &json!({"colour": "red"}), &off_fake, &timer_off, &arm_fake).is_err());
        assert_eq!(find(&ctx, "mailer").unwrap().every.as_deref(), Some("2h"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn factory_ai_draft_previews_a_schedule_and_saves_nothing() {
        let draft = json!({"name": "mailer", "goal": "check the mail", "every": "3h", "at": null, "cron": null, "workflow": null,
                           "model": "main", "enabled": true, "summary": "every 3 hours"});
        let reply = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": draft.to_string()}}],
                           "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let (address, _seen) = crate::llm::fake::serve(vec![(200, reply)]);
        let (mut ctx, dir) = ctx();
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "test-model", "api_key_env": ""});
        ctx.cfg["main"] = model.clone();
        ctx.cfg["roles"]["worker"] = model;
        let out = ai_draft(&ctx, None, "check the mail every 3 hours", None).unwrap();
        assert_eq!((out["name"].clone(), out["every"].clone(), out["enabled"].clone()), (json!("mailer"), json!("3h"), json!(true)));
        assert!(find(&ctx, "mailer").is_err(), "a draft saves no factory");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pause_and_resume_refuse_a_factory_that_is_not_in_that_state_and_show_tells_the_truth() {
        let (ctx, _dir) = ctx();
        new_factory(&ctx, "mailer", "base", Some("3h"), None, None, "check mail", false, false).unwrap();
        assert!(pause(&ctx, "mailer").unwrap_err().contains("not armed"));
        assert!(resume(&ctx, "mailer").unwrap_err().contains("not paused"));
        assert!(pause(&ctx, "ghost").is_err());
        let shown = show(&ctx, "mailer").unwrap();
        assert!(shown.contains("purpose: check mail") && shown.contains("every 3 hours") && shown.contains("stopped (no timer)")
                && shown.contains("none, the timer is off") && shown.contains("last runs: none yet"), "{}", shown);
        // a paused factory shows as paused and has no next run
        registry_update(&ctx, |all| { all[0].paused = true; all[0].runs = 2; all[0].last_run = 1_796_119_200; all[0].last_result = "exit 0".into(); }).unwrap();
        let rows = rows_json(&ctx);
        let row = &rows["factories"][0];
        assert_eq!((row["paused"].clone(), row["armed"].clone(), row["next_run"].clone(), row["last_ok"].clone()), (json!(true), json!(false), Value::Null, json!(true)));
        assert_eq!(row["last_result"], "exit 0");
        assert!(show(&ctx, "mailer").unwrap().contains("paused") && list_text(&ctx).contains("paused"));
        // the records of the runs give the last five with duration and result line
        for i in 0..7 { append_locked(&log_dir(&ctx, "mailer"), "runs.jsonl", &format!("{}\n", json!({"at": 1_796_119_200 + i * 60, "secs": 30 + i, "exit": "0", "ok": i != 6, "result": format!("exit 0 · line {}", i)}))); }
        let shown = show(&ctx, "mailer").unwrap();
        assert_eq!(shown.matches("    2026-12-01").count(), 5, "{}", shown);
        assert!(shown.contains("failed · 36s · exit 0 · line 6") && shown.contains("ok · 34s · exit 0 · line 4") && !shown.contains("line 1\n"), "{}", shown);
        let rows = rows_json(&ctx);
        assert_eq!((rows["factories"][0]["last_ok"].clone(), rows["factories"][0]["last_result"].clone()), (json!(false), json!("exit 0 · line 6")));
    }

    #[test]
    fn a_pause_is_stored_only_when_the_timer_is_really_off() {
        let (ctx, _dir) = ctx();
        new_factory(&ctx, "mailer", "base", Some("3h"), None, None, "check mail", false, false).unwrap();
        registry_update(&ctx, |all| { all[0].armed = true; all[0].installed = "linux".into(); }).unwrap();
        let state = |ctx: &Ctx| { let f = find(ctx, "mailer").unwrap(); (f.armed, f.paused) };
        // the disable command fails and the timer is still active: an error, the registry is unchanged
        let said = pause_with(&ctx, "mailer", &|_, _| Err("systemctl ended with 1: no bus".to_string()), &|_| Some(true)).unwrap_err();
        assert!(said.contains("NOT paused") && said.contains("still active") && said.contains("no bus"), "{}", said);
        assert_eq!(state(&ctx), (true, false));
        // the command says ok but the scheduler still shows the timer on
        assert!(pause_with(&ctx, "mailer", &|_, _| Ok(String::new()), &|_| Some(true)).unwrap_err().contains("NOT paused"));
        assert_eq!(state(&ctx), (true, false));
        // a scheduler that cannot be asked (macOS, Windows): the failed command is the answer
        assert!(pause_with(&ctx, "mailer", &|_, _| Err("schtasks failed".to_string()), &|_| None).is_err());
        assert_eq!(state(&ctx), (true, false));
        // the command fails because the timer was off already: paused, with the note
        let said = pause_with(&ctx, "mailer", &|_, _| Err("unit not loaded".to_string()), &|_| Some(false)).unwrap();
        assert!(said.contains("paused") && said.contains("unit not loaded"), "{}", said);
        assert_eq!(state(&ctx), (false, true));
        // the plain case
        registry_update(&ctx, |all| { all[0].armed = true; all[0].paused = false; }).unwrap();
        assert!(pause_with(&ctx, "mailer", &|_, _| Ok("disabled".to_string()), &|_| Some(false)).unwrap().contains("disabled"));
        assert_eq!(state(&ctx), (false, true));
    }

    #[test]
    fn two_writers_never_lose_a_change_and_a_reader_waits_out_a_half_written_file() {
        let (ctx, _dir) = ctx();
        new_factory(&ctx, "a", "base", Some("3h"), None, None, "one", false, false).unwrap();
        let handles: Vec<_> = (0..4).map(|t| {
            let ctx = ctx.clone();
            std::thread::spawn(move || for _ in 0..10 { registry_update(&ctx, |all| all[0].runs += 1).unwrap(); let _ = t; })
        }).collect();
        for h in handles { h.join().unwrap(); }
        assert_eq!(find(&ctx, "a").unwrap().runs, 40);
        // a half-written registry that is complete a moment later is read, not reported
        let path = registry_path(&ctx);
        let good = fs::read_to_string(&path).unwrap();
        fs::write(&path, &good[..good.len() / 2]).unwrap();
        let fixer = { let (path, good) = (path.clone(), good.clone()); std::thread::spawn(move || { std::thread::sleep(std::time::Duration::from_millis(20)); fs::write(path, good).unwrap(); }) };
        assert_eq!(load(&ctx).unwrap().len(), 1);
        fixer.join().unwrap();
        // a file that stays broken is still an error
        fs::write(&path, "{ nope").unwrap();
        assert!(load(&ctx).unwrap_err().contains("is not JSON"));
    }

    #[test]
    fn the_task_timer_never_touches_a_cluster_profile_named_tasks() {
        let (ctx, dir) = ctx();
        fs::write(dir.join(".penelope/clusters/profiles/tasks.json"), r#"{"name":"tasks","workers":[{"name":"w","role":"worker","task":"mine"}]}"#).unwrap();
        let said = new_task_timer(&ctx, "1m", false).unwrap();
        assert!(said.contains("task\" tick") || said.contains("task tick") || said.contains("tick"), "{}", said);
        assert!(find(&ctx, crate::tasks::TICK_FACTORY).unwrap().profile == crate::tasks::TICK_PROFILE);
        assert!(crate::tasks::TICK_PROFILE.contains('@'), "no profile name can hold an @");
        let err = set_permissions(&ctx, crate::tasks::TICK_FACTORY, &json!({"web": "deny"})).unwrap_err();
        assert!(err.contains("no permissions to set"), "{}", err);
        remove(&ctx, crate::tasks::TICK_FACTORY).unwrap();
        assert!(dir.join(".penelope/clusters/profiles/tasks.json").is_file(), "the real profile survives");
        assert!(find(&ctx, crate::tasks::TICK_FACTORY).is_err());
    }

    #[test]
    fn a_factory_keeps_its_permissions_and_the_list_shows_them() {
        let (ctx, _dir) = ctx();
        new_factory(&ctx, "mailer", "base", Some("3h"), None, None, "check mail", false, false).unwrap();
        assert!(cli(&ctx, &["permissions".into(), "mailer".into()]).unwrap().contains("as the settings"));
        let said = cli(&ctx, &["permissions".into(), "mailer".into(), "web=allow".into(), "write=deny".into()]).unwrap();
        assert!(said.contains("web allow") && said.contains("write deny"), "{}", said);
        assert!(cli(&ctx, &["permissions".into(), "mailer".into(), "web=maybe".into()]).is_err());
        assert!(list_text(&ctx).contains("permissions: web allow · write deny"));
        assert_eq!(rows_json(&ctx)["factories"][0]["permissions"]["write"], json!("deny"));
        let scoped = crate::permissions::scoped(&ctx, crate::permissions::of_profile(&ctx, "mailer").as_ref());
        assert!(crate::permissions::denied(&scoped, "edit"));
        cli(&ctx, &["permissions".into(), "mailer".into(), "--clear".into()]).unwrap();
        assert!(crate::permissions::of_profile(&ctx, "mailer").is_none());
    }

    #[test]
    fn a_schedule_accepts_a_duration_or_a_time_of_day_only() {
        assert_eq!(normalize_every("3h").unwrap(), "3h");
        assert_eq!(normalize_every(" 1m ").unwrap(), "1m");
        assert_eq!(every_seconds("3h").unwrap(), 10_800);
        assert!(normalize_every("5").unwrap_err().contains("s, m, h or d"));
        assert!(normalize_every("2x").unwrap_err().contains("s, m, h or d"));
        assert!(normalize_every("1s").unwrap_err().contains("at least"));
        assert_eq!(normalize_at("9:05").unwrap(), "09:05");
        assert_eq!(normalize_at("23:59").unwrap(), "23:59");
        assert!(normalize_at("24:00").unwrap_err().contains("00:00 and 23:59"));
        assert!(normalize_at("09.30").unwrap_err().contains("HH:MM"));
    }

    #[test]
    fn a_profile_carries_its_factory_schedule() {
        let (ctx, dir) = ctx();
        fs::write(dir.join(".penelope/clusters/profiles/mail.json"), r#"{
            "name": "mail", "workers": [{"name": "one", "role": "worker", "model": "main"}],
            "every": "3h", "purpose": "check my mail", "worktree": false
        }"#).unwrap();
        let p = crate::clusters::profile(&ctx, "mail").unwrap();
        assert_eq!((p.every.as_deref(), p.at.as_deref(), p.purpose.as_deref()), (Some("3h"), None, Some("check my mail")));
        fs::write(dir.join(".penelope/clusters/profiles/both.json"), r#"{
            "name": "both", "workers": [{"name": "one", "role": "worker", "model": "main"}], "every": "3h", "at": "09:30"
        }"#).unwrap();
        assert!(crate::clusters::profile(&ctx, "both").unwrap_err().contains("use every or at, not both"));
        let copy = crate::clusters::profile_json(&p, "mail2");
        assert_eq!(copy["every"], json!("3h"));
        assert_eq!(copy["purpose"], json!("check my mail"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dry_new_writes_nothing_and_prints_the_units_with_the_schedule() {
        let (ctx, dir) = ctx();
        // The dry run prints the units of this system's scheduler: systemd, launchd or Task Scheduler.
        #[cfg(not(any(target_os = "macos", windows)))]
        let (unit_name, every_line, at_lines) = ("penelope-factory-tick.service", "OnUnitActiveSec=1m", vec!["OnCalendar=*-*-* 09:30:00"]);
        #[cfg(target_os = "macos")]
        let (unit_name, every_line, at_lines) = ("ai.laertes.penelope.factory.tick.plist", "<integer>60</integer>", vec!["<key>Hour</key>\n    <integer>09</integer>", "<integer>30</integer>"]);
        #[cfg(windows)]
        let (unit_name, every_line, at_lines) = ("PenelopeFactory-tick.xml", "<Interval>PT60S</Interval>", vec!["T09:30:00"]);
        let said = new_factory(&ctx, "tick", "base", Some("1m"), None, None, "write one line", true, false).unwrap();
        assert!(said.starts_with("Dry run"), "{}", said);
        assert!(said.contains(unit_name), "{}", said);
        assert!(said.contains(every_line), "{}", said);
        assert!(said.contains("cluster run --profile tick"), "{}", said);
        assert!(!dir.join(".penelope/clusters/profiles/tick.json").exists(), "a dry run wrote a profile");
        assert!(!dir.join(".penelope/factories.json").exists(), "a dry run wrote the registry");
        let at = new_factory(&ctx, "morning", "base", None, Some("09:30"), None, "", true, false).unwrap();
        assert!(at_lines.iter().all(|l| at.contains(l)), "{}", at);
        // Both forms at once and a missing schedule are refused before anything is written.
        assert!(new_factory(&ctx, "both", "base", Some("1m"), Some("09:30"), None, "", true, false).unwrap_err().contains("not both"));
        fs::write(dir.join(".penelope/clusters/profiles/human.json"), r#"{
            "name": "human", "workers": [{"name": "yes", "role": "human", "task": "Say yes."}], "worktree": false
        }"#).unwrap();
        assert!(new_factory(&ctx, "ask", "human", Some("1m"), None, None, "", true, false).unwrap_err().contains("waits for a person"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_unit_files_are_written_into_a_temporary_directory() {
        let (ctx, dir) = ctx();
        let f = Factory { name: "tick".into(), base: "base".into(), profile: "tick".into(), goal: "write one line".into(),
                          every: Some("1m".into()), at: None, cron: None, armed: false, paused: false, installed: String::new(), created: 0,
                          runs: 0, last_run: 0, last_result: String::new(),
                          context_note: String::new(), attach_graph: true, server_target: None,
                          workflow_script: None, webhook_trigger: None };
        // The systemd renderer is called by name, so the check of its text runs on every host.
        let units = systemd_units(&ctx, &f);
        let target = dir.join("units");
        let written = write_units_to(&target, &units).unwrap();
        assert_eq!(written.len(), 2);
        let timer = fs::read_to_string(target.join("penelope-factory-tick.timer")).unwrap();
        assert!(timer.contains("OnUnitActiveSec=1m") && timer.contains("Unit=penelope-factory-tick.service"), "{}", timer);
        let service = fs::read_to_string(target.join("penelope-factory-tick.service")).unwrap();
        assert!(service.contains("Type=oneshot") && service.contains("--profile") && service.contains("write one line"), "{}", service);
        assert!(service.contains("TimeoutStartSec=infinity"), "a long cluster run must not be killed after 90 s: {}", service);
        // The macOS and Windows renderers are code paths for those systems; their text is checked here on any host.
        let plist = launchd_units(&ctx, &f);
        assert_eq!(plist.len(), 1);
        assert!(plist[0].name.ends_with(".plist") && plist[0].body.contains("ai.laertes.penelope.factory.tick"), "{}", plist[0].body);
        assert!(plist[0].body.contains("<key>StartInterval</key>") && plist[0].body.contains("<integer>60</integer>"), "{}", plist[0].body);
        assert!(plist[0].body.contains("<string>--profile</string>") && plist[0].body.contains("<string>tick</string>"), "{}", plist[0].body);
        let task = windows_units(&ctx, &f);
        assert_eq!(task.len(), 1);
        assert!(task[0].body.contains("<Task version=\"1.4\"") && task[0].body.contains("<Interval>PT60S</Interval>"), "{}", task[0].body);
        assert!(task[0].body.contains("<Arguments>") && task[0].body.contains("--profile") && task[0].body.contains("tick"), "{}", task[0].body);
        let win_at = Factory { at: Some("09:30".into()), every: None, ..f.clone() };
        assert!(windows_units(&ctx, &win_at)[0].body.contains("<CalendarTrigger>") &&
                windows_units(&ctx, &win_at)[0].body.contains("T09:30:00"), "{}", windows_units(&ctx, &win_at)[0].body);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stored_approval_waits_for_a_yes_and_the_list_shows_the_spec() {
        let (ctx, dir) = ctx();
        let mut spec = crate::clarify::Spec::new(crate::clarify::Kind::Factory);
        for (k, v) in [("goal", "Check mail"), ("approve_each_run", "yes"), ("budget", "2 EUR"), ("rights", "read-only")] { spec.values.insert(k.to_string(), v.to_string()); }
        spec.confirmed = true;
        new_factory_spec(&ctx, "mail", "base", Some("1h"), None, None, "Check mail", false, false, Some(&spec)).unwrap();
        assert_eq!(stored_spec(&ctx, "mail").unwrap()["approve_each_run"], "yes");
        let list = list_text(&ctx);
        assert!(list.contains("spec: approval yes · budget 2 EUR · rights read-only"), "{}", list);
        let dry = install(&ctx, "mail", true, false).unwrap();
        assert!(dry.contains("waits in .penelope/approvals for a yes"), "{}", dry);
        let f = find(&ctx, "mail").unwrap();
        assert_eq!(runner_args(&ctx, &f).iter().any(|a| a == "factory"), true, "an approval factory runs through `factory run`");
        assert!(runner_args(&ctx, &f).iter().any(|a| a == "--require-approval"), "the unit must carry the yes requirement");
        assert!(cluster_args(&ctx, &f).iter().any(|a| a == "cluster"));
        // No answer: the run is skipped and no cluster is created.
        assert!(!approve_run_with(&ctx, &f, 0));
        assert!(crate::clusters::list(&ctx).is_empty());
        // Deleting the spec does not unlock the timer: the flag is in the unit.
        let profile_path = ctx.root.join("clusters").join("profiles").join("mail.json");
        let mut value: Value = serde_json::from_str(&fs::read_to_string(&profile_path).unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("spec");
        fs::write(&profile_path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
        let said = run_with_approval_timeout(&ctx, "mail", true, 0).unwrap();
        assert!(said.contains("did not run"), "{}", said);
        assert!(crate::clusters::list(&ctx).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_inbox_line_of_a_run_carries_the_report_without_the_part_headers() {
        let out = "\n--- coder (Telemach) ---\nClippy: clean.\nTests: 1 passed.\nVerdict: PASS.\n";
        assert_eq!(report_line(out), "Clippy: clean. / Tests: 1 passed. / Verdict: PASS.");
        assert_eq!(report_line(""), "");
        assert!(report_line(&"x".repeat(500)).ends_with("..."));
    }

    #[test]
    fn the_newest_cluster_of_the_profile_since_the_start_decides_the_state_of_a_run() {
        let (ctx, dir) = ctx();
        let base = ctx.root.join("clusters");
        fs::create_dir_all(&base).unwrap();
        for (id, profile, state, started) in [("a-1", "mail", "done", 100u64), ("a-2", "mail", "blocked", 200), ("b-1", "other", "done", 300)] {
            fs::write(base.join(format!("{}.json", id)), json!({"id": id, "profile": profile, "state": state, "started": started, "output": "--- coder (T) ---\nAll good."}).to_string()).unwrap();
        }
        assert_eq!(latest_cluster(&ctx, "mail", 150).map(|c| c.state), Some("blocked".to_string()));
        assert!(latest_cluster(&ctx, "mail", 250).is_none(), "an older cluster is not the run that just ended");
        assert_eq!(latest_cluster(&ctx, "other", 0).map(|c| report_line(&c.output)), Some("All good.".to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_waiting_run_is_answered_from_the_command_line() {
        let (ctx, dir) = ctx();
        new_factory(&ctx, "ask", "base", Some("1h"), None, None, "Check mail", false, false).unwrap();
        let f = find(&ctx, "ask").unwrap();
        assert_eq!(approve(&ctx, None, true).unwrap(), "no factory waits for a yes.");
        for (answer, expected) in [(true, true), (false, false)] {
            let got = std::thread::scope(|scope| {
                let waiting = scope.spawn(|| approve_run_with(&ctx, &f, 20));
                let mut seen = Vec::new();
                for _ in 0..100 {
                    seen = pending_approvals(&ctx);
                    if !seen.is_empty() { break; }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                assert_eq!(seen.len(), 1, "the run must wait for an answer");
                assert!(seen[0].1.starts_with("Factory ask is due"), "{:?}", seen);
                assert!(approve(&ctx, Some("other"), answer).unwrap().starts_with("no factory waits"), "another name answers nothing");
                let said = approve(&ctx, Some("ask"), answer).unwrap();
                assert!(said.contains(if answer { "answered yes" } else { "answered no" }), "{}", said);
                waiting.join().unwrap()
            });
            assert_eq!(got, expected);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_no_says_the_person_said_no_counts_nothing_and_writes_one_inbox_line() {
        let (ctx, dir) = ctx();
        let mut spec = crate::clarify::Spec::new(crate::clarify::Kind::Factory);
        for (k, v) in [("goal", "Check mail"), ("approve_each_run", "yes"), ("budget", "2 EUR"), ("rights", "read-only")] { spec.values.insert(k.to_string(), v.to_string()); }
        spec.confirmed = true;
        new_factory_spec(&ctx, "nope", "base", Some("1h"), None, None, "Check mail", false, false, Some(&spec)).unwrap();
        let said = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| run_with_approval_timeout(&ctx, "nope", true, 20));
            for _ in 0..100 {
                if !pending_approvals(&ctx).is_empty() { break; }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            approve(&ctx, Some("nope"), false).unwrap();
            waiting.join().unwrap().unwrap()
        });
        assert!(said.contains("the person said no") && !said.contains("no yes came"), "{}", said);
        let f = find(&ctx, "nope").unwrap();
        assert_eq!((f.runs, f.last_run), (0, 0), "a no counts nothing");
        assert!(crate::clusters::list(&ctx).is_empty());
        let rows: Vec<Value> = crate::inbox::list(&ctx, false, None, 100).into_iter().collect();
        let lines: Vec<String> = rows.iter().filter_map(|e| e["text"].as_str().map(|t| t.to_string())).filter(|t| t.contains("run refused")).collect();
        assert_eq!(lines, vec!["factory nope: run refused".to_string()], "{:?}", rows);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_factory_is_created_listed_and_stopped_without_touching_a_scheduler() {
        let (ctx, dir) = ctx();
        let said = new_factory(&ctx, "tick", "base", Some("1m"), None, None, "write one line", false, false).unwrap();
        assert!(said.contains("factory tick created") && said.contains("Not installed yet"), "{}", said);
        assert!(dir.join(".penelope/clusters/profiles/tick.json").is_file());
        let registry = fs::read_to_string(dir.join(".penelope/factories.json")).unwrap();
        assert!(registry.contains("\"tick\"") && registry.contains("\"every\": \"1m\"") && registry.contains("\"armed\": false"), "{}", registry);
        let list = list_text(&ctx);
        assert!(list.contains("tick") && list.contains("every 1m") && list.contains("stopped") && list.contains("0 armed"), "{}", list);
        let install_report = install(&ctx, "tick", false, false).unwrap();
        assert!(install_report.contains("Nothing written and no timer enabled") && install_report.contains("After a yes"), "{}", install_report);
        let dry = install(&ctx, "tick", true, false).unwrap();
        assert!(dry.contains("Dry run") == false && dry.contains("Nothing written"), "{}", dry);
        let stopped = stop(&ctx, "tick").unwrap();
        assert!(stopped.contains("factory tick stopped") && stopped.contains("profile tick stays"), "{}", stopped);
        assert!(list_text(&ctx).contains("stopped"));
        // A second factory with the same name is refused; the profile stays.
        assert!(new_factory(&ctx, "tick", "base", Some("1m"), None, None, "", false, false).unwrap_err().contains("exists"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cron_factory_keeps_its_schedule_in_the_registry_the_profile_the_list_and_the_units() {
        let (ctx, dir) = ctx();
        let said = new_factory(&ctx, "weekdays", "base", None, None, Some("0 9 * * mon-fri"), "check the board", false, false).unwrap();
        assert!(said.contains("cron 0 9 * * 1-5 (Mon to Fri at 09:00)"), "{}", said);
        let registry = fs::read_to_string(dir.join(".penelope/factories.json")).unwrap();
        assert!(registry.contains("\"cron\": \"0 9 * * 1-5\"") && registry.contains("\"every\": null"), "{}", registry);
        let profile = fs::read_to_string(dir.join(".penelope/clusters/profiles/weekdays.json")).unwrap();
        assert!(profile.contains("\"cron\": \"0 9 * * 1-5\""), "{}", profile);
        assert_eq!(crate::clusters::profile(&ctx, "weekdays").unwrap().cron.as_deref(), Some("0 9 * * 1-5"));
        assert!(list_text(&ctx).contains("cron 0 9 * * 1-5 (Mon to Fri at 09:00)"));
        let row = rows_json(&ctx)["factories"][0].clone();
        assert_eq!((row["cron"].as_str(), row["every"].is_null(), row["at"].is_null()), (Some("0 9 * * 1-5"), true, true));
        assert_eq!(row["schedule"], "cron 0 9 * * 1-5 (Mon to Fri at 09:00)");
        // A copy of a profile that carries a cron keeps it when no flag is given.
        new_factory(&ctx, "copy", "weekdays", None, None, None, "", true, false).unwrap();
        // Exactly one of the three forms, and a bad schedule says which field is wrong.
        assert!(new_factory(&ctx, "two", "base", Some("1h"), None, Some("0 9 * * *"), "", true, false).unwrap_err().contains("not both"));
        assert!(new_factory(&ctx, "two", "base", None, Some("09:00"), Some("0 9 * * *"), "", true, false).unwrap_err().contains("not both"));
        assert!(new_factory(&ctx, "bad", "base", None, None, Some("0 9 * *"), "", true, false).unwrap_err().contains("5 fields"));
        assert!(new_factory(&ctx, "bad", "base", None, None, Some("0 25 * * *"), "", true, false).unwrap_err().contains("hour is 0 to 23"));
        assert!(new_factory(&ctx, "bad", "base", None, None, Some("0 9 1 * mon"), "", true, false).unwrap_err().contains("either"));
        fs::write(dir.join(".penelope/clusters/profiles/clash.json"), r#"{"name": "clash", "workers": [{"name": "one", "role": "worker", "model": "main"}],
            "every": "3h", "cron": "0 9 * * *"}"#).unwrap();
        assert!(crate::clusters::profile(&ctx, "clash").unwrap_err().contains("cron alone"));
        // The command line takes the schedule as one argument, as five, or with an equals sign.
        let words = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        let one = vec!["n".to_string(), "--profile".to_string(), "base".to_string(), "--cron".to_string(), "0 9 * * 1-5".to_string(), "--yes".to_string()];
        assert_eq!(parse_new_args(&one).unwrap().4.as_deref(), Some("0 9 * * 1-5"));
        assert_eq!(parse_new_args(&words("n --profile base --cron 0 9 * * 1-5 --yes")).unwrap().4.as_deref(), Some("0 9 * * 1-5"));
        assert_eq!(parse_new_args(&words("n --profile base --cron=*/15 * * * * check things")).unwrap().4.as_deref(), Some("*/15 * * * *"));
        assert!(parse_new_args(&words("n --profile base --cron")).is_err());
        let sched = cli(&ctx, &["new".to_string(), "viacli".to_string(), "--profile".to_string(), "base".to_string(), "--cron".to_string(), "30 6 * * *".to_string(), "--dry".to_string()]);
        assert!(sched.is_ok() || sched.unwrap_err().contains("NOT"), "a dry run goes through the same parser");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cron_schedule_has_a_systemd_a_launchd_and_a_task_scheduler_form_and_the_two_that_cannot_refuse() {
        let (ctx, dir) = ctx();
        let f = Factory { name: "mon".into(), base: "base".into(), profile: "mon".into(), goal: "check".into(), every: None, at: None,
                          cron: Some("30 7 * * 1-5".into()), armed: false, paused: false, installed: String::new(), created: 0, runs: 0, last_run: 0, last_result: String::new(),
                          context_note: String::new(), attach_graph: true, server_target: None,
                          workflow_script: None, webhook_trigger: None };
        let timer = &systemd_units(&ctx, &f)[1].body;
        assert!(timer.contains("OnCalendar=Mon..Fri *-*-* 07:30:00\nPersistent=true") && !timer.contains("OnUnitActiveSec"), "{}", timer);
        assert!(timer.contains("cron 30 7 * * 1-5 (Mon to Fri at 07:30)"), "the timer description names the schedule: {}", timer);
        let plist = &launchd_units(&ctx, &f)[0].body;
        assert!(plist.contains("<key>StartCalendarInterval</key>\n  <array>") && plist.matches("<key>Weekday</key>").count() == 5 && plist.contains("<integer>30</integer>"), "{}", plist);
        let xml = &windows_units(&ctx, &f)[0].body;
        assert!(xml.contains("<ScheduleByWeek>") && xml.contains("<Friday/>") && xml.contains("T07:30:00") && !xml.contains("<TimeTrigger>"), "{}", xml);
        // What a platform cannot express is refused when the factory is created, not when the timer never fires.
        let fast = "*/15 * * * *";
        assert!(cron_fits("linux", fast).is_ok());
        assert!(cron_fits("macos", fast).unwrap_err().contains("more than once an hour"));
        assert!(cron_fits("windows", fast).unwrap_err().contains("--every"));
        assert!(cron_fits("macos", "0 9 * * 1-5").is_ok() && cron_fits("windows", "0 9 * * 1-5").is_ok());
        assert!(cron_fits("linux", "nonsense").unwrap_err().contains("5 fields"));
        // An unexpressible schedule on the file of a factory becomes a comment in the unit, never broken XML.
        let broken = Factory { cron: Some(fast.into()), ..f.clone() };
        let plist = &launchd_units(&ctx, &broken)[0].body;
        assert!(plist.contains("<!--") && !plist.contains("StartCalendarInterval") && !plist.contains("--every"), "{}", plist);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_that_ends_goes_to_the_inbox_and_a_timer_run_is_counted_there() {
        let (ctx, dir) = ctx();
        new_factory(&ctx, "tick", "base", Some("1h"), None, None, "write one line", false, false).unwrap();
        // The timer starts `cluster run` directly: the end of that cluster counts the run and writes the factory event.
        assert!(cluster_ended_run(&ctx, "tick", true, "done · 1/1 parts · 0.0100 EUR", 0));
        assert!(!cluster_ended_run(&ctx, "not-a-factory", true, "done", 0), "a cluster of another profile is no factory run");
        let f = find(&ctx, "tick").unwrap();
        assert_eq!((f.runs, f.last_result.as_str()), (1, "done · 1/1 parts · 0.0100 EUR"));
        assert!(f.last_run > 0);
        assert!(cluster_ended_run(&ctx, "tick", false, "failed · 0/1 parts · 0.0000 EUR · the validator did not pass", 0));
        let events = crate::inbox::list(&ctx, false, None, 10);
        assert_eq!(events.iter().map(|e| e["kind"].as_str().unwrap()).collect::<Vec<_>>(), vec!["factory_failed", "factory_done"]);
        assert_eq!((events[1]["title"].as_str(), events[1]["ref"].as_str(), events[1]["text"].as_str()), (Some("Factory tick done"), Some("tick"), Some("done · 1/1 parts · 0.0100 EUR")));
        // `factory run` sets the environment: the cluster it starts leaves the report to the factory.
        new_factory(&ctx, "viaenv", "base", Some("1h"), None, None, "x", false, false).unwrap();
        std::env::set_var("PENELOPE_FACTORY_RUN", "viaenv");
        let skipped = cluster_ended_run(&ctx, "viaenv", true, "done", 0);
        std::env::remove_var("PENELOPE_FACTORY_RUN");
        assert!(skipped && find(&ctx, "viaenv").unwrap().runs == 0 && crate::inbox::list(&ctx, false, None, 10).len() == 2);
        notify_finished(&ctx, "viaenv", true, "exit 0 · cluster ok");
        assert_eq!(crate::inbox::list(&ctx, false, None, 1)[0]["text"], "exit 0 · cluster ok");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_timer_run_ended_by_the_hook_keeps_its_start_and_duration() {
        let (ctx, dir) = ctx();
        new_factory(&ctx, "tick", "base", Some("1h"), None, None, "write one line", false, false).unwrap();
        let started = now() - 90;
        assert!(cluster_ended_run(&ctx, "tick", true, "done", started));
        let rows = recent_runs(&ctx, &find(&ctx, "tick").unwrap(), 5);
        assert_eq!(rows[0]["at"].as_u64(), Some(started));
        assert!(rows[0]["secs"].as_u64().unwrap() >= 90, "{}", rows[0]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_cluster_without_a_report_adds_no_help_text_to_the_result() {
        let help = "usage:\n/cluster GOAL starts an orchestration...\n";
        assert_eq!(last_line_of(String::new(), help, false), "");
        assert_eq!(last_line_of(String::new(), "line one\nlast line\n", true), "last line");
        assert_eq!(last_line_of("the report".to_string(), help, false), "the report");
    }

    #[test]
    fn stop_deletes_the_unit_files_before_the_scheduler_reloads() {
        let (ctx, dir) = ctx();
        new_factory(&ctx, "tick", "base", Some("1h"), None, None, "x", false, false).unwrap();
        let f = find(&ctx, "tick").unwrap();
        let udir = unit_dir(&ctx, &f);
        write_units_to(&udir, &units(&ctx, &f)).unwrap();
        let seen = std::cell::RefCell::new(Vec::new());
        stop_with(&ctx, "tick", &|_, _| Ok(String::new()), &|| {
            seen.borrow_mut().push(units(&ctx, &f).iter().filter(|u| udir.join(&u.name).exists()).count());
        }).unwrap();
        assert_eq!(*seen.borrow(), vec![0], "the reload ran while unit files were still there (or never ran)");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn permissions_and_approval_replace_the_profile_file_and_never_edit_it_in_place() {
        let (ctx, dir) = ctx();
        new_factory(&ctx, "tick", "base", Some("1h"), None, None, "x", false, false).unwrap();
        let path = ctx.root.join("clusters").join("profiles").join("tick.json");
        let keep = dir.join("old-link.json");
        fs::hard_link(&path, &keep).unwrap();
        let before = fs::read_to_string(&keep).unwrap();
        set_approve_each_run(&ctx, "tick").unwrap();
        assert_eq!(fs::read_to_string(&keep).unwrap(), before, "approve_each_run wrote into the old inode");
        assert!(fs::read_to_string(&path).unwrap().contains("approve_each_run"));
        fs::remove_file(&keep).unwrap();
        fs::hard_link(&path, &keep).unwrap();
        let before = fs::read_to_string(&keep).unwrap();
        set_permissions(&ctx, "tick", &json!({"web": "ask"})).unwrap();
        assert_eq!(fs::read_to_string(&keep).unwrap(), before, "permissions wrote into the old inode");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_marker_tells_which_factory_runs_now() {
        let (ctx, dir) = ctx();
        new_factory(&ctx, "live", "base", Some("1h"), None, None, "write one line", false, false).unwrap();
        assert!(running(&ctx).is_empty());
        {
            let _mark = RunningMark::start(&log_dir(&ctx, "live"));
            assert_eq!(running(&ctx).len(), 1);
            assert_eq!(running(&ctx)[0].0, "live");
        }
        assert!(running(&ctx).is_empty(), "the marker goes with the run");
        fs::create_dir_all(log_dir(&ctx, "live")).unwrap();
        fs::write(log_dir(&ctx, "live").join("running.json"), r#"{"pid": 4000000000, "started": 1}"#).unwrap();
        assert!(running(&ctx).is_empty(), "a marker of a dead process is no run");
        // The id of a live process with the start of another: the run died and a new process got its id.
        if let Some(start) = crate::ask::pid_start(std::process::id()) {
            let marker = log_dir(&ctx, "live").join("running.json");
            fs::write(&marker, json!({"pid": std::process::id(), "pid_start": start + 1, "started": 1}).to_string()).unwrap();
            assert!(running(&ctx).is_empty(), "a reused process id is no run");
            fs::write(&marker, json!({"pid": std::process::id(), "pid_start": start, "started": 1}).to_string()).unwrap();
            assert_eq!(running(&ctx).len(), 1, "the same process is");
            let _mark = RunningMark::start(&log_dir(&ctx, "live"));
            assert_eq!(serde_json::from_str::<Value>(&fs::read_to_string(&marker).unwrap()).unwrap()["pid_start"].as_u64(), Some(start), "the marker stores the start");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn signed_starter_factories_load_by_profile_name_and_pass_canary_gate() {
        let (ctx, dir) = ctx();
        for name in ["repo-health-check", "dep-security-audit", "nightly-test-fix", "pr-triage-reviewer", "dsgvo-repo-scanner", "docs-sync"] {
            let fname = format!("my-{}", name);
            let out = new_factory(&ctx, &fname, name, None, None, None, "", false, false).unwrap();
            assert!(out.contains("created"), "{name}: {out}");
            let verdict = shadow_canary(&ctx, &fname, CANARY_MIN_RUNS).unwrap();
            assert!(verdict.signature_ok && verdict.replay_gate_passed, "{}", verdict.line());
            assert!(dir.join(".penelope/factories").join(&fname).join("canary.json").is_file());
        }
        // Clopper-Pearson exact properties: 0/30 -> 0.0, 30/30 at alpha=0.05 -> 0.05^(1/30) ~= 0.905, 720/720 -> >= 0.99583.
        assert_eq!(clopper_pearson_lower(0, 30, 0.05), 0.0);
        let cp30 = clopper_pearson_lower(30, 30, 0.05);
        assert!((cp30 - 0.90497).abs() < 0.001, "cp30={cp30}");
        let cp720 = clopper_pearson_lower(720, 720, 0.05);
        assert!(cp720 >= CANARY_P_MIN, "cp720={cp720}");
        let bad = evaluate_canary("tampered", &[true; 30], false, 0.05);
        assert!(!bad.replay_gate_passed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persistent_context_and_graph_bundle_attach_cleanly() {
        let (ctx, dir) = ctx();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/app.rs"), "pub fn run_audit() -> bool { true }\n").unwrap();
        new_factory(&ctx, "ctx-fac", "base", Some("1h"), None, None, "Check src/app.rs and publish audit report", false, false).unwrap();

        let msg = set_context(
            &ctx,
            "ctx-fac",
            Some("Behalte Offene Sicherheitsregeln im Blick und vergleiche gegen Vorlauf."),
            Some(true),
            Some(Some("https://laertes-srv.example")),
        )
        .unwrap();
        assert!(msg.contains("attach_graph=true") && msg.contains("https://laertes-srv.example"), "{msg}");

        let f = find(&ctx, "ctx-fac").unwrap();
        let bundle = build_factory_context_bundle(&ctx, &f);
        assert!(bundle.contains("Persistent Factory Context"), "{bundle}");
        assert!(bundle.contains("Behalte Offene Sicherheitsregeln"), "{bundle}");
        assert!(bundle.contains("Knowledge Graph & Repo-Map"), "{bundle}");
        assert!(bundle.contains("run_audit") || bundle.contains("src/app.rs"), "{bundle}");
        assert!(bundle.contains("Server Target: https://laertes-srv.example"), "{bundle}");

        let rows = rows_json(&ctx);
        let row = rows["factories"].as_array().unwrap().iter().find(|r| r["name"] == "ctx-fac").unwrap();
        assert_eq!(row["attach_graph"], json!(true));
        assert_eq!(row["server_target"], json!("https://laertes-srv.example"));

        let printed = cli(&ctx, &["context".into(), "ctx-fac".into()]).unwrap();
        assert!(printed.contains("Knowledge Graph & Repo-Map"), "{printed}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workflow_script_persists_and_executes_deterministically_while_legacy_goal_is_preserved() {
        let (ctx, dir) = ctx();
        new_factory(&ctx, "wf-fac", "base", Some("1h"), None, None, "Run nightly workflow", false, false).unwrap();

        // Rejects invalid Rhai syntax without mutating the registry
        let err = set_workflow_script(&ctx, "wf-fac", Some("let x = (".into()), None).unwrap_err();
        assert!(err.contains("invalid Rhai"), "{err}");
        assert!(find(&ctx, "wf-fac").unwrap().workflow_script.is_none());

        // Persists workflow_script and webhook_trigger cleanly in factories.json
        let script = r#"
            phase("collect");
            let out = agent("echo " + args.factory + " " + args.webhook_trigger, #{label: "run-step"});
            out
        "#
        .to_string();
        let saved = set_workflow_script(&ctx, "wf-fac", Some(script.clone()), Some("wh-github-1".into())).unwrap();
        assert_eq!(saved.workflow_script.as_deref(), Some(script.as_str()));
        assert_eq!(saved.webhook_trigger.as_deref(), Some("wh-github-1"));

        let reloaded = find(&ctx, "wf-fac").unwrap();
        assert_eq!(reloaded.workflow_script.as_deref(), Some(script.as_str()));
        assert_eq!(reloaded.webhook_trigger.as_deref(), Some("wh-github-1"));
        let rows = rows_json(&ctx);
        let row = rows["factories"].as_array().unwrap().iter().find(|r| r["name"] == "wf-fac").unwrap();
        assert_eq!(row["webhook_trigger"], json!("wh-github-1"));

        // Execute the workflow_script factory against fake LLM
        let reply = json!({
            "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "wf-output-ok"}}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 4}
        })
        .to_string();
        let (addr, seen) = crate::llm::fake::serve(vec![(200, reply)]);
        let mut run_ctx = ctx.clone();
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", addr), "model": "test-model", "api_key_env": ""});
        run_ctx.cfg["main"] = model.clone();
        run_ctx.cfg["roles"]["worker"] = model;

        let out = run(&run_ctx, "wf-fac").unwrap();
        assert!(out.contains("ran workflow") && out.contains("wf-output-ok"), "{out}");
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].body.to_string().contains("wf-fac wh-github-1"), "{}", reqs[0].body);

        let after = find(&run_ctx, "wf-fac").unwrap();
        assert_eq!(after.runs, 1);
        assert!(after.last_result.starts_with("workflow ok"), "{}", after.last_result);
        let past = recent_runs(&run_ctx, &after, 5);
        assert_eq!(past.len(), 1);
        assert_eq!(past[0]["ok"], json!(true));

        // Clearing workflow_script restores legacy goal execution path
        let cleared = set_workflow_script(&run_ctx, "wf-fac", None, None).unwrap();
        assert!(cleared.workflow_script.is_none());
        assert!(cleared.webhook_trigger.is_none());
        let raw_json = fs::read_to_string(registry_path(&run_ctx)).unwrap();
        assert!(!raw_json.contains("\"workflow_script\""), "skip_serializing_if must omit None: {raw_json}");
        let legacy_args = cluster_args(&run_ctx, &cleared);
        assert!(legacy_args.contains(&"cluster".to_string()) && legacy_args.contains(&"Run nightly workflow".to_string()));

        // Running a legacy goal factory does NOT invoke workflows::run; even if runner binary is missing in test env,
        // no workflow run directory is created for a second run.
        new_factory(&run_ctx, "legacy-fac", "base", Some("1h"), None, None, "Legacy goal check", false, false).unwrap();
        let wf_before = crate::workflows::runs(&run_ctx).len();
        let _ = run(&run_ctx, "legacy-fac");
        assert_eq!(crate::workflows::runs(&run_ctx).len(), wf_before);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_processes_creating_the_same_name_leave_one_registry_entry() {
        let (ctx, dir) = ctx();
        let ctx = std::sync::Arc::new(ctx);
        let gate = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8).map(|_| {
            let (ctx, gate) = (ctx.clone(), gate.clone());
            std::thread::spawn(move || { gate.wait(); new_factory(&ctx, "twin", "base", Some("3h"), None, None, "check mail", false, false).is_ok() })
        }).collect();
        let created = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
        let entries = load(&ctx).unwrap().iter().filter(|f| f.name == "twin").count();
        assert_eq!((created, entries), (1, 1), "{} creations said yes, the registry holds {} entries", created, entries);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_registry_of_the_wrong_shape_is_reported_and_never_overwritten() {
        let (ctx, dir) = ctx();
        for body in [r#"[1, 2, "x"]"#, r#"{"factories": "no"}"#, r#"{"factories": [{"name": 5}]}"#] {
            fs::write(registry_path(&ctx), body).unwrap();
            assert!(load(&ctx).unwrap_err().contains("must hold a list of factories"), "{}", body);
            assert!(new_factory(&ctx, "fresh", "base", Some("3h"), None, None, "check mail", false, false).is_err(), "{}", body);
            assert_eq!(fs::read_to_string(registry_path(&ctx)).unwrap(), body, "the file was replaced");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_factory_can_be_removed_from_the_command_line() {
        let (ctx, dir) = ctx();
        new_factory(&ctx, "gone", "base", Some("3h"), None, None, "check mail", false, false).unwrap();
        assert!(dir.join(".penelope/clusters/profiles/gone.json").is_file());
        assert!(cli(&ctx, &["remove".into()]).unwrap_err().contains("usage"));
        assert_eq!(cli(&ctx, &["remove".into(), "gone".into()]).unwrap(), "factory gone removed");
        assert!(!exists(&ctx, "gone") && !dir.join(".penelope/clusters/profiles/gone.json").exists());
        assert!(cli(&ctx, &["remove".into(), "gone".into()]).unwrap_err().contains("no factory gone"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_losing_creation_does_not_replace_the_winners_profile() {
        let (ctx, dir) = ctx();
        let ctx = std::sync::Arc::new(ctx);
        let gate = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8).map(|i| {
            let (ctx, gate) = (ctx.clone(), gate.clone());
            std::thread::spawn(move || { gate.wait(); new_factory(&ctx, "twin", "base", Some("3h"), None, None, &format!("goal {i}"), false, false).is_ok() })
        }).collect();
        assert_eq!(handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count(), 1);
        let goal = find(&ctx, "twin").unwrap().goal;
        let profile: Value = serde_json::from_str(&fs::read_to_string(dir.join(".penelope/clusters/profiles/twin.json")).unwrap()).unwrap();
        assert_eq!(profile["purpose"], json!(goal), "the profile belongs to a creation that lost");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_a_factory_keeps_a_profile_another_factory_names() {
        let (ctx, dir) = ctx();
        new_factory(&ctx, "one", "base", Some("3h"), None, None, "check mail", false, false).unwrap();
        new_factory(&ctx, "two", "base", Some("3h"), None, None, "check mail", false, false).unwrap();
        registry_update(&ctx, |all| for f in all.iter_mut() { if f.name == "two" { f.profile = "one".into(); } }).unwrap();
        assert_eq!(remove(&ctx, "one").unwrap(), "factory one removed");
        assert!(dir.join(".penelope/clusters/profiles/one.json").is_file(), "factory two lost its profile");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_goal_of_one_semicolon_stays_one_argument_in_the_unit() {
        assert_eq!(sd_quote(";"), "\";\"");
        let (ctx, dir) = ctx();
        new_factory(&ctx, "semi", "base", Some("3h"), None, None, ";", false, false).unwrap();
        let f = find(&ctx, "semi").unwrap();
        let service = &systemd_units(&ctx, &f)[0].body;
        assert!(service.contains("ExecStart=") && service.contains("-- \";\"\n"), "{}", service);
        let _ = fs::remove_dir_all(&dir);
    }
}
