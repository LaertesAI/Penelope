//! Skill care: how often a skill is used, when it goes stale, when it is archived and when it is deleted.
//!
//! Every skill folder under `.penelope/skills/NAME/` holds a `.usage.json` (use count, last use, creation, state, pin,
//! lock, proof) and a `.changes.json` (what changed, when, why). A skill counts as used when its body is loaded into a
//! turn: through the tool `skill`, or by the lookup at the start of a session. The care run does three things:
//!
//! 1. Idle for 30 days: state `stale`. The skill stays in the index.
//! 2. Idle for 45 days: the folder moves to `.penelope/skills/.archive/`. It leaves the index and can be restored.
//! 3. 90 days in the archive: the folder is deleted. One line stays in `.penelope/skills/.care.log`.
//!
//! A pinned skill is never archived or deleted. A locked skill is never changed by Penelope (no patch, no overwrite);
//! care still moves it. The run happens at the start of a session, at most once a day, and with `penelope skills care`.
//! The day counts 30, 45 and 90 are the owner's wish and a guess; Hermes uses 14 and 30 and never deletes.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

pub const STALE_DAYS: u64 = 30;
pub const ARCHIVE_DAYS: u64 = 45;
pub const DELETE_DAYS: u64 = 90;
const DAY: u64 = 86_400;

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn date(secs: u64) -> String {
    crate::sessions::stamp(secs).chars().take(10).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Usage {
    pub use_count: u64,
    pub last_used_at: u64,
    pub created_at: u64,
    pub archived_at: u64,
    /// `active`, `stale` or `archived`.
    pub state: String,
    pub pinned: bool,
    pub locked: bool,
    /// `untested`, `proven` or `unproven` (see `prove`).
    pub proof: String,
    /// True for a skill that no usage file described when it was first read (written by hand or by an older version).
    /// Care archives it but never deletes it, until it has been used once.
    pub protected: bool,
}

impl Usage {
    fn fresh(created_at: u64) -> Usage {
        Usage { use_count: 0, last_used_at: 0, created_at, archived_at: 0, state: "active".into(), pinned: false, locked: false, proof: "untested".into(), protected: false }
    }

    fn to_value(&self) -> Value {
        json!({"use_count": self.use_count, "last_used_at": self.last_used_at, "created_at": self.created_at, "archived_at": self.archived_at,
               "state": self.state, "pinned": self.pinned, "locked": self.locked, "proof": self.proof, "protected": self.protected})
    }

    /// The last day the skill was alive: its last use, or its creation when it was never used.
    pub fn last_alive(&self) -> u64 {
        self.last_used_at.max(self.created_at)
    }

    pub fn idle_days(&self, clock: u64) -> u64 {
        clock.saturating_sub(self.last_alive()) / DAY
    }
}

fn skill_dir(ctx: &Ctx, name: &str) -> PathBuf {
    crate::skills::dir(ctx).join(name)
}

pub fn archive_dir(ctx: &Ctx) -> PathBuf {
    crate::skills::dir(ctx).join(".archive")
}

fn folder_of(ctx: &Ctx, name: &str) -> Option<(PathBuf, bool)> {
    let live = skill_dir(ctx, name);
    if live.join("SKILL.md").is_file() {
        return Some((live, false));
    }
    let old = archive_dir(ctx).join(name);
    old.join("SKILL.md").is_file().then_some((old, true))
}

fn mtime(path: &std::path::Path) -> u64 {
    fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or_else(now)
}

fn read_usage(folder: &std::path::Path) -> Usage {
    let created = mtime(&folder.join("SKILL.md"));
    let Some(v) = fs::read_to_string(folder.join(".usage.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) else {
        return Usage { protected: true, ..Usage::fresh(created) };
    };
    Usage {
        use_count: v["use_count"].as_u64().unwrap_or(0),
        last_used_at: v["last_used_at"].as_u64().unwrap_or(0),
        created_at: v["created_at"].as_u64().unwrap_or(created),
        archived_at: v["archived_at"].as_u64().unwrap_or(0),
        state: v["state"].as_str().unwrap_or("active").to_string(),
        pinned: v["pinned"].as_bool().unwrap_or(false),
        locked: v["locked"].as_bool().unwrap_or(false),
        proof: v["proof"].as_str().unwrap_or("untested").to_string(),
        protected: v["protected"].as_bool().unwrap_or(false),
    }
}

fn write_usage(folder: &std::path::Path, u: &Usage) {
    let _ = fs::write(folder.join(".usage.json"), serde_json::to_string_pretty(&u.to_value()).unwrap_or_default());
}

/// The usage of a skill, live or archived. A skill without a file counts as created when its `SKILL.md` was written.
pub fn usage(ctx: &Ctx, name: &str) -> Usage {
    match folder_of(ctx, name) {
        Some((folder, _)) => read_usage(&folder),
        None => Usage::fresh(now()),
    }
}

fn update(ctx: &Ctx, name: &str, f: impl FnOnce(&mut Usage)) -> Result<Usage, String> {
    let (folder, _) = folder_of(ctx, name).ok_or_else(|| format!("no skill named {}", name))?;
    let mut u = read_usage(&folder);
    f(&mut u);
    write_usage(&folder, &u);
    Ok(u)
}

/// A skill body went into a turn: one more use, last use now, state active again.
pub fn touch(ctx: &Ctx, name: &str) {
    let clock = now();
    if skill_dir(ctx, name).join("SKILL.md").is_file() {
        let _ = update(ctx, name, |u| { u.use_count += 1; u.last_used_at = clock; u.state = "active".into(); u.protected = false; });
    }
}

/// Writes the usage of a new skill. Called when a skill is first written.
pub fn init(ctx: &Ctx, name: &str) {
    let folder = skill_dir(ctx, name);
    if folder.join(".usage.json").is_file() || !folder.join("SKILL.md").is_file() {
        return;
    }
    write_usage(&folder, &Usage::fresh(now()));
}

pub fn locked(ctx: &Ctx, name: &str) -> bool {
    folder_of(ctx, name).map(|(f, _)| read_usage(&f).locked).unwrap_or(false)
}

/// Adds one entry to the change log of a skill: what changed and why.
pub fn log_change(ctx: &Ctx, name: &str, what: &str, why: &str) {
    let Some((folder, _)) = folder_of(ctx, name) else { return };
    let mut entries = changes_of(&folder);
    entries.push(json!({"at": now(), "what": what.chars().take(300).collect::<String>(), "why": why.chars().take(300).collect::<String>()}));
    let keep = entries.len().saturating_sub(200);
    let _ = fs::write(folder.join(".changes.json"), serde_json::to_string_pretty(&json!({"entries": &entries[keep..]})).unwrap_or_default());
}

fn changes_of(folder: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(folder.join(".changes.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["entries"].as_array().cloned()).unwrap_or_default()
}

/// The change log of a skill, oldest first.
pub fn changes(ctx: &Ctx, name: &str) -> Vec<Value> {
    folder_of(ctx, name).map(|(f, _)| changes_of(&f)).unwrap_or_default()
}

fn names_in(dir: &std::path::Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dir).map(|r| r.flatten().filter(|e| e.path().join("SKILL.md").is_file() && !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
    out.sort();
    out
}

fn care_log(ctx: &Ctx, line: &str) {
    use std::io::Write;
    let _ = fs::create_dir_all(crate::skills::dir(ctx));
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(crate::skills::dir(ctx).join(".care.log")) {
        let _ = writeln!(f, "{} {}", date(now()), line);
    }
}

/// Moves a skill into the archive. The person may archive a pinned skill; the care run never does.
pub fn archive(ctx: &Ctx, name: &str, why: &str) -> Result<String, String> {
    let live = skill_dir(ctx, name);
    if !live.join("SKILL.md").is_file() {
        return Err(format!("no active skill named {}", name));
    }
    let to = archive_dir(ctx).join(name);
    fs::create_dir_all(archive_dir(ctx)).map_err(|e| e.to_string())?;
    // An older copy in the archive is moved aside first and removed only after the new one is in place.
    let aside = archive_dir(ctx).join(format!(".{}.old", name));
    let _ = fs::remove_dir_all(&aside);
    let had_old = to.exists();
    if had_old {
        fs::rename(&to, &aside).map_err(|e| format!("cannot move the old archive copy of {}: {}", name, e))?;
    }
    let clock = now();
    update(ctx, name, |u| { u.state = "archived".into(); u.archived_at = clock; })?;
    log_change(ctx, name, "archived", why);
    if let Err(e) = fs::rename(&live, &to) {
        if had_old {
            let _ = fs::rename(&aside, &to);
        }
        return Err(format!("cannot move {}: {}", name, e));
    }
    let _ = fs::remove_dir_all(&aside);
    Ok(format!("skill {} archived: {}", name, why))
}

/// Brings a skill back from the archive. Its last use is set to now, so the next care run does not archive it again.
pub fn restore(ctx: &Ctx, name: &str) -> Result<String, String> {
    let from = archive_dir(ctx).join(name);
    if !from.join("SKILL.md").is_file() {
        return Err(format!("no archived skill named {}", name));
    }
    let live = skill_dir(ctx, name);
    if live.exists() {
        return Err(format!("a skill named {} exists already", name));
    }
    fs::rename(&from, &live).map_err(|e| format!("cannot move {}: {}", name, e))?;
    let clock = now();
    update(ctx, name, |u| { u.state = "active".into(); u.last_used_at = clock; u.archived_at = 0; })?;
    log_change(ctx, name, "restored", "restored from the archive by the person");
    Ok(format!("skill {} restored", name))
}

/// Sets or clears pin or lock.
pub fn set_flag(ctx: &Ctx, name: &str, flag: &str, on: bool) -> Result<String, String> {
    update(ctx, name, |u| match flag { "pinned" => u.pinned = on, _ => u.locked = on })?;
    log_change(ctx, name, &format!("{} {}", flag, if on { "set" } else { "cleared" }), "by the person");
    Ok(format!("skill {} {} {}", name, flag, if on { "set" } else { "cleared" }))
}

/// Sets the proof state of a skill: `proven` or `unproven`.
pub fn set_proof(ctx: &Ctx, name: &str, proof: &str, why: &str) -> Result<(), String> {
    update(ctx, name, |u| u.proof = proof.to_string())?;
    log_change(ctx, name, &format!("proof: {}", proof), why);
    Ok(())
}

/// One care run at `clock`. With `dry` nothing changes and the lines say what would happen.
pub fn care(ctx: &Ctx, clock: u64, dry: bool) -> Vec<String> {
    let mut out = Vec::new();
    for name in names_in(&crate::skills::dir(ctx)) {
        let folder = skill_dir(ctx, &name);
        let u = read_usage(&folder);
        if u.pinned {
            continue;
        }
        let idle = u.idle_days(clock);
        if idle >= ARCHIVE_DAYS {
            let why = format!("idle for {} days", idle);
            if dry {
                out.push(format!("would archive {} ({})", name, why));
            } else if archive(ctx, &name, &why).is_ok() {
                out.push(format!("archived {} ({})", name, why));
            }
        } else if idle >= STALE_DAYS && u.state == "active" {
            if dry {
                out.push(format!("would mark {} stale (idle for {} days)", name, idle));
            } else {
                let _ = update(ctx, &name, |u| u.state = "stale".into());
                log_change(ctx, &name, "stale", &format!("idle for {} days", idle));
                out.push(format!("marked {} stale (idle for {} days)", name, idle));
            }
        }
    }
    for name in names_in(&archive_dir(ctx)) {
        let folder = archive_dir(ctx).join(&name);
        let u = read_usage(&folder);
        if u.pinned || u.archived_at == 0 || (u.protected && u.use_count == 0) {
            continue;          // a pinned skill, and a hand-made one that was never used, are never deleted
        }
        let days = clock.saturating_sub(u.archived_at) / DAY;
        if days >= DELETE_DAYS {
            if dry {
                out.push(format!("would delete {} ({} days in the archive)", name, days));
            } else if fs::remove_dir_all(&folder).is_ok() {
                care_log(ctx, &format!("deleted {} after {} days in the archive, {} uses", name, days, u.use_count));
                out.push(format!("deleted {} ({} days in the archive)", name, days));
            }
        }
    }
    out
}

/// The care run of a session start: at most once a day. A missing skills folder does nothing.
pub fn care_if_due(ctx: &Ctx) -> Vec<String> {
    let dir = crate::skills::dir(ctx);
    if !dir.is_dir() {
        return Vec::new();
    }
    let marker = dir.join(".care");
    let clock = now();
    let last = fs::read_to_string(&marker).ok().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0);
    if clock.saturating_sub(last) < DAY {
        return Vec::new();
    }
    let _ = fs::write(&marker, clock.to_string());
    care(ctx, clock, false)
}

/// One skill as the lists show it.
#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub description: String,
    pub usage: Usage,
    pub archived: bool,
}

pub fn rows(ctx: &Ctx) -> Vec<Row> {
    let mut out = Vec::new();
    for (dir, archived) in [(crate::skills::dir(ctx), false), (archive_dir(ctx), true)] {
        for name in names_in(&dir) {
            let folder = dir.join(&name);
            let text = fs::read_to_string(folder.join("SKILL.md")).unwrap_or_default();
            out.push(Row { description: crate::skills::front(&text, "description").unwrap_or_default(), usage: read_usage(&folder), name, archived });
        }
    }
    out
}

fn flags(u: &Usage) -> String {
    let mut f = Vec::new();
    if u.pinned { f.push("pinned"); }
    if u.locked { f.push("locked"); }
    if u.proof == "unproven" { f.push("unproven"); }
    if f.is_empty() { String::new() } else { format!(" [{}]", f.join(", ")) }
}

fn when(secs: u64) -> String {
    if secs == 0 { "never".to_string() } else { date(secs) }
}

/// `penelope skills list`: one line per skill, archived ones last.
pub fn list_text(ctx: &Ctx) -> String {
    let rows = rows(ctx);
    if rows.is_empty() {
        return "no skill yet. Penelope writes one only when it pays off: a new language in the project, a long iteration the person accepted, or the same procedure three times.\n".to_string();
    }
    let mut out = String::new();
    for r in &rows {
        out.push_str(&format!("{} · {} · used {} times, last {}{} · {}\n", r.name, if r.archived { "archived" } else { &r.usage.state },
                              r.usage.use_count, when(r.usage.last_used_at), flags(&r.usage), r.description.chars().take(80).collect::<String>()));
    }
    out
}

/// `penelope skills show NAME`.
pub fn show_text(ctx: &Ctx, name: &str) -> Result<String, String> {
    let (folder, archived) = folder_of(ctx, name).ok_or_else(|| format!("no skill named {}", name))?;
    let u = read_usage(&folder);
    let text = fs::read_to_string(folder.join("SKILL.md")).unwrap_or_default();
    let mut out = format!("{}{}\n  state {} · used {} times · last used {} · created {}{}\n", name, if archived { " (archived)" } else { "" },
                          if archived { "archived" } else { &u.state }, u.use_count, when(u.last_used_at), when(u.created_at), flags(&u));
    out.push_str(&format!("  {}\n", crate::skills::front(&text, "description").unwrap_or_default()));
    out.push_str(&format!("  why: {}\n", why_line(&text)));
    let log = changes_of(&folder);
    if log.is_empty() {
        out.push_str("  changes: none\n");
    } else {
        out.push_str("  changes:\n");
        for e in log.iter().rev().take(10) {
            out.push_str(&format!("    {} · {} · {}\n", when(e["at"].as_u64().unwrap_or(0)), e["what"].as_str().unwrap_or(""), e["why"].as_str().unwrap_or("")));
        }
    }
    Ok(out)
}

fn signal_words(kind: &str) -> &'static str {
    match kind {
        "language" => "a language or framework that the project had not used before",
        "accepted" => "a long iteration that the person accepted",
        "repeat" => "the same procedure three times",
        "struggle" => "a run that needed help: failed calls and corrections of the person",
        _ => "unknown (the skill has no signal in its front matter)",
    }
}

fn why_line(text: &str) -> String {
    let kind = crate::skills::front(text, "signal").unwrap_or_default();
    let detail = crate::skills::front(text, "signal_detail").unwrap_or_default();
    format!("{}{}", signal_words(&kind), if detail.is_empty() { String::new() } else { format!(": {}", detail) })
}

/// The Beleg of a skill: why it exists. The signal, the detail, the sessions and the date.
pub fn why_text(ctx: &Ctx, name: &str) -> Result<String, String> {
    let (folder, _) = folder_of(ctx, name).ok_or_else(|| format!("no skill named {}", name))?;
    let text = fs::read_to_string(folder.join("SKILL.md")).unwrap_or_default();
    let get = |k: &str| crate::skills::front(&text, k).unwrap_or_default();
    let u = read_usage(&folder);
    let sessions = if get("sessions").is_empty() { "none recorded".to_string() } else { get("sessions") };
    Ok(format!("{}\n  why: {}\n  sessions: {}\n  date: {}\n  project: {}, topic: {}\n  used {} times, proof {}\n", name, why_line(&text), sessions,
               if get("created").is_empty() { date(u.created_at) } else { get("created") }, get("project"), get("topic"), u.use_count, u.proof))
}

/// The same data as JSON for a front end (the desktop): one object per skill with the Beleg.
pub fn overview_json(ctx: &Ctx) -> Value {
    Value::Array(rows(ctx).into_iter().map(|r| {
        let text = fs::read_to_string(if r.archived { archive_dir(ctx) } else { crate::skills::dir(ctx) }.join(&r.name).join("SKILL.md")).unwrap_or_default();
        json!({"name": r.name, "description": r.description, "state": if r.archived { "archived".to_string() } else { r.usage.state.clone() },
               "use_count": r.usage.use_count, "last_used_at": r.usage.last_used_at, "created_at": r.usage.created_at,
               "pinned": r.usage.pinned, "locked": r.usage.locked, "proof": r.usage.proof,
               "beleg": {"signal": crate::skills::front(&text, "signal").unwrap_or_default(), "detail": crate::skills::front(&text, "signal_detail").unwrap_or_default(),
                         "sessions": crate::skills::front(&text, "sessions").unwrap_or_default(), "date": crate::skills::front(&text, "created").unwrap_or_default()}})
    }).collect())
}

/// What a run needed. A field that was not measured is `None`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Measure {
    pub calls: Option<u64>,
    pub tokens: Option<u64>,
    pub passed: bool,
}

/// The A/B rule: a skill is kept when the run with it passed and needed fewer tool calls or fewer tokens than the run
/// without it. A run with it that failed, or a tie, makes it `unproven`. A field that one of the two runs lacks is not
/// compared. With no field to compare the verdict is `None`: nothing is decided.
pub fn verdict(with: Measure, without: Measure) -> Option<bool> {
    let calls = with.calls.zip(without.calls).map(|(a, b)| a < b);
    let tokens = with.tokens.zip(without.tokens).map(|(a, b)| a < b);
    if calls.is_none() && tokens.is_none() {
        return None;
    }
    Some(with.passed && (calls == Some(true) || tokens == Some(true)))
}

/// Records the verdict of an A/B pair on the skill and in its change log. Returns the line for the person.
pub fn prove(ctx: &Ctx, name: &str, with: Measure, without: Measure) -> Result<String, String> {
    let Some(kept) = verdict(with, without) else {
        return Err("nothing to compare: the two runs share no measured field (tool calls or tokens)".to_string());
    };
    let line = format!("with the skill: {} calls, {} tokens, {}; without: {} calls, {} tokens",
                       with.calls.map(|c| c.to_string()).unwrap_or("-".into()), with.tokens.map(|c| c.to_string()).unwrap_or("-".into()),
                       if with.passed { "passed" } else { "FAILED" }, without.calls.map(|c| c.to_string()).unwrap_or("-".into()), without.tokens.map(|c| c.to_string()).unwrap_or("-".into()));
    set_proof(ctx, name, if kept { "proven" } else { "unproven" }, &line)?;
    Ok(format!("skill {} {}: {}", name, if kept { "proven" } else { "marked unproven" }, line))
}

/// The tokens and the pass state of an eval run (`eval/runs/ID.json`), summed over its tasks. The run record holds no
/// tool call count, so `calls` is `None`.
pub fn measure_of_run(ctx: &Ctx, id: &str) -> Result<Measure, String> {
    let run = crate::eval::load_run(ctx, id)?;
    let results = run["results"].as_array().ok_or_else(|| format!("eval run {} has no results", id))?;
    let tokens: u64 = results.iter().map(|r| r["tokens_in"].as_u64().unwrap_or(0) + r["tokens_out"].as_u64().unwrap_or(0)).sum();
    Ok(Measure { calls: None, tokens: Some(tokens), passed: !results.is_empty() && results.iter().all(|r| r["passed"].as_bool().unwrap_or(false)) })
}

fn arg_after(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned()
}

/// `penelope skills list|show|why|pin|unpin|lock|unlock|archive|restore|care|prove`.
pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let verb = args.first().map(String::as_str).unwrap_or("list");
    let name = args.get(1).filter(|a| !a.starts_with("--")).cloned().unwrap_or_default();
    let need = || if name.is_empty() { Err(format!("usage: penelope skills {} NAME", verb)) } else { Ok(()) };
    match verb {
        "list" => Ok(list_text(ctx)),
        "show" => { need()?; show_text(ctx, &name) }
        "why" => { need()?; why_text(ctx, &name) }
        "pin" => { need()?; set_flag(ctx, &name, "pinned", true) }
        "unpin" => { need()?; set_flag(ctx, &name, "pinned", false) }
        "lock" => { need()?; set_flag(ctx, &name, "locked", true) }
        "unlock" => { need()?; set_flag(ctx, &name, "locked", false) }
        "archive" => { need()?; archive(ctx, &name, "archived by the person") }
        "restore" => { need()?; restore(ctx, &name) }
        "care" => {
            let dry = args.iter().any(|a| a == "--dry-run");
            let lines = care(ctx, now(), dry);
            if !dry {
                let _ = fs::create_dir_all(crate::skills::dir(ctx));
                let _ = fs::write(crate::skills::dir(ctx).join(".care"), now().to_string());
            }
            Ok(if lines.is_empty() { "nothing to do: no skill is stale, due for the archive or due for deletion\n".to_string() } else { format!("{}\n", lines.join("\n")) })
        }
        "prove" => {
            need()?;
            let (a, b) = (arg_after(args, "--with"), arg_after(args, "--without"));
            let (Some(a), Some(b)) = (a, b) else { return Err("usage: penelope skills prove NAME --with EVAL_RUN_ID --without EVAL_RUN_ID".to_string()) };
            prove(ctx, &name, measure_of_run(ctx, &a)?, measure_of_run(ctx, &b)?).map(|l| format!("{}\n", l))
        }
        "offers" | "yes" | "no" => crate::learnoffer::cli(ctx, args),
        _ => Err(format!("unknown skills command {}. Use list, show, why, pin, unpin, lock, unlock, archive, restore, care [--dry-run], prove, offers, yes ID or no ID.", verb)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str) -> (Ctx, PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-skillcare-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".penelope")).unwrap();
        (crate::config::load(&dir.join(".penelope")), dir)
    }

    fn skill(ctx: &Ctx, name: &str) {
        crate::skills::write(ctx, name, "A skill for the care tests.", "A body that is long enough for the writer.").unwrap();
    }

    #[test]
    fn a_use_counts_and_a_new_skill_has_a_usage_file() {
        let (ctx, dir) = ctx("count");
        skill(&ctx, "ui-creation-laertes");
        let u = usage(&ctx, "ui-creation-laertes");
        assert_eq!((u.use_count, u.state.as_str(), u.pinned, u.locked, u.proof.as_str()), (0, "active", false, false, "untested"));
        assert!(skill_dir(&ctx, "ui-creation-laertes").join(".usage.json").is_file());
        touch(&ctx, "ui-creation-laertes");
        touch(&ctx, "ui-creation-laertes");
        let u = usage(&ctx, "ui-creation-laertes");
        assert_eq!(u.use_count, 2);
        assert!(u.last_used_at > 0);
        // the skill tool counts through skill_body
        let _ = crate::plugins::skill_body(&ctx, "ui-creation-laertes");
        assert_eq!(usage(&ctx, "ui-creation-laertes").use_count, 3);
        // a missing skill is not created by a touch
        touch(&ctx, "missing-skill");
        assert!(!skill_dir(&ctx, "missing-skill").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    fn age(ctx: &Ctx, name: &str, days: u64) {
        let clock = now();
        update(ctx, name, |u| { u.created_at = clock - days * DAY; u.last_used_at = 0; }).unwrap();
    }

    #[test]
    fn care_marks_stale_then_archives_then_deletes_and_leaves_pinned_alone() {
        let (ctx, dir) = ctx("care");
        for n in ["fresh-skill", "old-skill", "very-old-skill", "pinned-old"] { skill(&ctx, n); }
        age(&ctx, "fresh-skill", 5);
        age(&ctx, "old-skill", 31);
        age(&ctx, "very-old-skill", 46);
        age(&ctx, "pinned-old", 300);
        set_flag(&ctx, "pinned-old", "pinned", true).unwrap();
        let dry = care(&ctx, now(), true);
        assert!(dry.iter().any(|l| l.starts_with("would mark old-skill stale")) && dry.iter().any(|l| l.starts_with("would archive very-old-skill")), "{:?}", dry);
        assert_eq!(dry.len(), 2, "a dry run lists, the pinned and the fresh skill are not named: {:?}", dry);
        assert_eq!(usage(&ctx, "old-skill").state, "active", "a dry run changes nothing");
        let lines = care(&ctx, now(), false);
        assert_eq!(lines.len(), 2, "{:?}", lines);
        assert_eq!(usage(&ctx, "old-skill").state, "stale");
        assert_eq!(usage(&ctx, "fresh-skill").state, "active");
        assert!(archive_dir(&ctx).join("very-old-skill/SKILL.md").is_file() && !skill_dir(&ctx, "very-old-skill").exists());
        assert!(skill_dir(&ctx, "pinned-old").join("SKILL.md").is_file(), "pin keeps the skill out of the archive");
        // out of the index
        let names: Vec<String> = crate::skills::list(&ctx).into_iter().map(|(n, _)| n).collect();
        assert!(!names.contains(&"very-old-skill".to_string()) && names.contains(&"old-skill".to_string()), "{:?}", names);
        // 91 days later the archived skill is deleted, the pinned one stays
        let later = now() + 91 * DAY;
        let gone = care(&ctx, later, false);
        assert!(gone.iter().any(|l| l.starts_with("deleted very-old-skill")), "{:?}", gone);
        assert!(!archive_dir(&ctx).join("very-old-skill").exists());
        assert!(skill_dir(&ctx, "pinned-old").join("SKILL.md").is_file());
        assert!(fs::read_to_string(crate::skills::dir(&ctx).join(".care.log")).unwrap().contains("deleted very-old-skill"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hand_made_skill_is_archived_but_never_deleted_until_it_was_used() {
        let (ctx, dir) = ctx("hand");
        let folder = skill_dir(&ctx, "my-notes");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("SKILL.md"), "---\nname: my-notes\ndescription: Notes that I wrote by hand.\n---\n\nA body that is long enough.").unwrap();
        assert!(usage(&ctx, "my-notes").protected, "no usage file: protected");
        age(&ctx, "my-notes", 50);
        assert_eq!(care(&ctx, now(), false).len(), 1);
        assert!(archive_dir(&ctx).join("my-notes/SKILL.md").is_file());
        assert!(care(&ctx, now() + 500 * DAY, false).is_empty(), "never deleted");
        assert!(archive_dir(&ctx).join("my-notes/SKILL.md").is_file());
        // a Penelope skill is not protected and is deleted
        skill(&ctx, "made-here");
        assert!(!usage(&ctx, "made-here").protected);
        archive(&ctx, "made-here", "test").unwrap();
        assert!(care(&ctx, now() + 100 * DAY, false).iter().any(|l| l.starts_with("deleted made-here")));
        // a use lifts the protection
        restore(&ctx, "my-notes").unwrap();
        touch(&ctx, "my-notes");
        assert!(!usage(&ctx, "my-notes").protected);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_archive_copy_is_replaced_through_a_move_aside_and_leaves_no_old_folder() {
        let (ctx, dir) = ctx("swap");
        skill(&ctx, "twice");
        archive(&ctx, "twice", "first").unwrap();
        fs::write(archive_dir(&ctx).join("twice/marker.txt"), "old").unwrap();
        // a second skill of the same name goes to the archive: the old copy is replaced, no .old folder is left
        skill(&ctx, "twice");
        archive(&ctx, "twice", "second").unwrap();
        assert!(archive_dir(&ctx).join("twice/SKILL.md").is_file() && !archive_dir(&ctx).join("twice/marker.txt").exists());
        assert!(!archive_dir(&ctx).join(".twice.old").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pinned_skill_in_the_archive_is_never_deleted_and_restore_resets_the_clock() {
        let (ctx, dir) = ctx("restore");
        skill(&ctx, "keep-me");
        archive(&ctx, "keep-me", "test").unwrap();
        set_flag(&ctx, "keep-me", "pinned", true).unwrap();
        assert!(care(&ctx, now() + 400 * DAY, false).is_empty());
        assert!(archive_dir(&ctx).join("keep-me/SKILL.md").is_file());
        restore(&ctx, "keep-me").unwrap();
        assert_eq!(usage(&ctx, "keep-me").state, "active");
        assert!(restore(&ctx, "keep-me").is_err());
        let log = changes(&ctx, "keep-me");
        assert!(log.iter().any(|e| e["what"] == "archived") && log.iter().any(|e| e["what"] == "restored"), "{:?}", log);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_care_run_of_a_session_start_happens_once_a_day() {
        let (ctx, dir) = ctx("daily");
        skill(&ctx, "old-skill");
        age(&ctx, "old-skill", 50);
        assert_eq!(care_if_due(&ctx).len(), 1);
        assert!(archive_dir(&ctx).join("old-skill").is_dir());
        skill(&ctx, "other-skill");
        age(&ctx, "other-skill", 50);
        assert!(care_if_due(&ctx).is_empty(), "the second call on the same day does nothing");
        assert!(skill_dir(&ctx, "other-skill").is_dir());
        fs::write(crate::skills::dir(&ctx).join(".care"), (now() - 2 * DAY).to_string()).unwrap();
        assert_eq!(care_if_due(&ctx).len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_locked_skill_refuses_an_overwrite() {
        let (ctx, dir) = ctx("lock");
        skill(&ctx, "fixed-skill");
        set_flag(&ctx, "fixed-skill", "locked", true).unwrap();
        let err = crate::skills::write(&ctx, "fixed-skill", "Another description of it.", "Another body that is long enough.").unwrap_err();
        assert!(err.contains("locked"), "{}", err);
        set_flag(&ctx, "fixed-skill", "locked", false).unwrap();
        assert!(crate::skills::write(&ctx, "fixed-skill", "Another description of it.", "Another body that is long enough.").is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_ab_rule_keeps_a_skill_only_when_it_saves_calls_or_tokens() {
        let m = |calls, tokens, passed| Measure { calls, tokens, passed };
        assert_eq!(verdict(m(Some(5), Some(900), true), m(Some(9), Some(800), true)), Some(true), "fewer calls is enough");
        assert_eq!(verdict(m(None, Some(700), true), m(None, Some(800), true)), Some(true));
        assert_eq!(verdict(m(Some(9), Some(900), true), m(Some(9), Some(900), true)), Some(false), "a tie is not a saving");
        assert_eq!(verdict(m(Some(2), Some(100), false), m(Some(9), Some(900), true)), Some(false), "a failed run with the skill proves nothing");
        assert_eq!(verdict(m(Some(2), None, true), m(None, Some(5), true)), None);
        let (ctx, dir) = ctx("prove");
        skill(&ctx, "maybe-skill");
        let line = prove(&ctx, "maybe-skill", m(Some(9), None, true), m(Some(5), None, true)).unwrap();
        assert!(line.contains("marked unproven"), "{}", line);
        assert_eq!(usage(&ctx, "maybe-skill").proof, "unproven");
        assert!(list_text(&ctx).contains("unproven"));
        prove(&ctx, "maybe-skill", m(Some(3), None, true), m(Some(5), None, true)).unwrap();
        assert_eq!(usage(&ctx, "maybe-skill").proof, "proven");
        assert_eq!(changes(&ctx, "maybe-skill").len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_eval_run_gives_tokens_and_the_pass_state() {
        let (ctx, dir) = ctx("run");
        let runs = ctx.root.join("eval/runs");
        fs::create_dir_all(&runs).unwrap();
        fs::write(runs.join("with1.json"), json!({"results": [{"id": "a", "passed": true, "tokens_in": 100, "tokens_out": 20}]}).to_string()).unwrap();
        fs::write(runs.join("without1.json"), json!({"results": [{"id": "a", "passed": true, "tokens_in": 300, "tokens_out": 20}]}).to_string()).unwrap();
        skill(&ctx, "tokens-skill");
        let args: Vec<String> = ["prove", "tokens-skill", "--with", "with1", "--without", "without1"].iter().map(|s| s.to_string()).collect();
        let out = cli(&ctx, &args).unwrap();
        assert!(out.contains("proven") && !out.contains("unproven"), "{}", out);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_cli_lists_shows_and_explains() {
        let (ctx, dir) = ctx("cli");
        crate::skills::write_meta(&ctx, "ui-creation-laertes", "UI creation for the laertes project.", "A body that is long enough for the writer.",
            &[("signal", "accepted".into()), ("signal_detail", "6 turns on the same files, then \"passt\"".into()), ("sessions", "s1, s2".into()), ("created", "2026-11-30".into()), ("project", "laertes".into()), ("topic", "ui creation".into())]).unwrap();
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let why = cli(&ctx, &a(&["why", "ui-creation-laertes"])).unwrap();
        assert!(why.contains("a long iteration that the person accepted") && why.contains("passt") && why.contains("s1, s2") && why.contains("2026-11-30"), "{}", why);
        assert!(cli(&ctx, &a(&["pin", "ui-creation-laertes"])).is_ok());
        let list = cli(&ctx, &a(&["list"])).unwrap();
        assert!(list.contains("ui-creation-laertes · active · used 0 times, last never [pinned]"), "{}", list);
        let show = cli(&ctx, &a(&["show", "ui-creation-laertes"])).unwrap();
        assert!(show.contains("changes:") && show.contains("pinned set"), "{}", show);
        assert!(cli(&ctx, &a(&["archive", "ui-creation-laertes"])).is_ok());
        assert!(cli(&ctx, &a(&["list"])).unwrap().contains("archived"));
        assert!(cli(&ctx, &a(&["restore", "ui-creation-laertes"])).is_ok());
        assert!(cli(&ctx, &a(&["care", "--dry-run"])).unwrap().contains("nothing to do"));
        assert!(cli(&ctx, &a(&["show"])).is_err() && cli(&ctx, &a(&["nope"])).is_err());
        let j = overview_json(&ctx);
        assert_eq!(j[0]["beleg"]["signal"], "accepted");
        assert_eq!(j[0]["pinned"], true);
        let _ = fs::remove_dir_all(&dir);
    }
}
