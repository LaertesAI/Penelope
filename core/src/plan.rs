//! The plan of a large task: phases with steps, kept in a file and changed by step id.
//!
//! A long plan is written once with `plan steps`. Later calls send only the change (`set`: id and state), and the
//! answer lists only the steps that are open and ready, so the tokens of a plan are paid once, not every turn. The file
//! `plan-steps.json` lives next to `plan.json`, so it survives a compaction and a resume. `plan.json` keeps the flat list
//! the side panel and the terminal show.
//!
//! The planner is code, with no model call. It checks the plan (cycles, unknown ids, steps without a check, two parallel
//! steps that write the same file), computes the waves and the critical path, and names the steps that must be split or
//! merged. Every problem is one short sentence with the ids, so the model can repair it in the next call.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;

/// A step with more files than this must be split.
pub const MAX_FILES: usize = 5;
/// Size of a step: S is one or two tool calls, M a handful, L is too big and is split.
const SIZES: [&str; 3] = ["S", "M", "L"];
/// Who does a step: the main turn, the weak model that only reads (scout), a worker in a worktree, or the person.
const EXECS: [&str; 4] = ["main", "scout", "worker", "person"];
/// Verbs that open one piece of work. Two of them in one goal mean two steps.
const VERBS: &[&str] = &[
    "add", "fix", "rename", "remove", "delete", "refactor", "write", "test", "update", "create", "move", "implement", "document",
    "migrate", "replace", "extract", "split", "merge", "wire", "change", "build", "review", "benchmark", "deploy", "install",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub id: String,
    pub phase: String,
    pub goal: String,
    pub files: Vec<String>,
    pub needs: Vec<String>,
    pub check: String,
    pub size: String,
    pub exec: String,
    pub state: String,
    pub note: String,
}

impl Step {
    fn to_json(&self) -> Value {
        json!({"id": self.id, "phase": self.phase, "goal": self.goal, "files": self.files, "needs": self.needs,
               "check": self.check, "size": self.size, "exec": self.exec, "state": self.state, "note": self.note})
    }

    fn from_json(v: &Value) -> Step {
        let list = |k: &str| -> Vec<String> {
            match &v[k] {
                Value::Array(a) => a.iter().filter_map(|x| x.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
                Value::String(s) => s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
                _ => Vec::new(),
            }
        };
        let text = |k: &str| v[k].as_str().unwrap_or("").trim().to_string();
        let size = text("size").to_uppercase();
        let exec = text("exec").to_lowercase();
        let exec = match exec.as_str() { "weak" => "scout".to_string(), "human" | "user" => "person".to_string(), e => e.to_string() };
        Step {
            id: text("id"),
            phase: text("phase"),
            goal: text("goal"),
            files: list("files"),
            needs: list("needs"),
            check: text("check"),
            size: if SIZES.contains(&size.as_str()) { size } else { "M".to_string() },
            exec: if EXECS.contains(&exec.as_str()) { exec } else { "main".to_string() },
            state: norm_state(&text("state")),
            note: text("note"),
        }
    }
}

fn norm_state(s: &str) -> String {
    match s.trim().to_lowercase().as_str() {
        "done" | "completed" | "finished" => "done",
        "doing" | "in_progress" | "running" | "active" => "doing",
        "failed" | "blocked" | "error" => "failed",
        "skipped" | "cancelled" => "skipped",
        _ => "pending",
    }
    .to_string()
}

fn weight(size: &str) -> u32 {
    match size { "S" => 1, "L" => 8, _ => 3 }
}

/// A session id as a file name.
fn clean(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).take(120).collect()
}

/// The chat this call belongs to. A sub-session has a plan of its own, so the chat that only lends its grants does not
/// count. Empty when nobody named one: the terminal command, an outside MCP client, the first turn of the `claude` command.
fn chat_of(ctx: &Ctx) -> String {
    let own = ctx.cfg["_session"].as_str().unwrap_or("").to_string();
    let live = || Some(crate::gates::live_session()).filter(|s| !s.is_empty());
    let env = || std::env::var("PENELOPE_SESSION").ok();
    clean(&Some(own).filter(|s| !s.is_empty()).or_else(live).or_else(env).unwrap_or_default())
}

/// Every chat has its own plan. With one file for the project a new chat began with the done steps of an old one, and two
/// chats at the same time wrote into each other's plan.
fn file_of(ctx: &Ctx, chat: &str) -> std::path::PathBuf {
    if chat.is_empty() { ctx.root.join("plan-steps.json") } else { ctx.root.join("plans").join(format!("{}.json", chat)) }
}

fn path(ctx: &Ctx) -> std::path::PathBuf {
    file_of(ctx, &chat_of(ctx))
}

/// The chat goes on under another session id: its plan moves with it.
pub fn carry(ctx: &Ctx, old: &str, new: &str) {
    let (old, new) = (clean(old), clean(new));
    if !old.is_empty() && !new.is_empty() && old != new {
        let to = file_of(ctx, &new);
        if !to.exists() { let _ = fs::rename(file_of(ctx, &old), to); }
    }
}

/// The first turn of the `claude` command learns its session id only at the end. A plan written since `began` is its own.
pub fn adopt(ctx: &Ctx, new: &str, began: std::time::SystemTime) {
    let (from, to) = (file_of(ctx, ""), file_of(ctx, &clean(new)));
    let fresh = from.metadata().and_then(|m| m.modified()).map(|t| t >= began).unwrap_or(false);
    if from != to && fresh && !to.exists() {
        if let Some(dir) = to.parent() { let _ = fs::create_dir_all(dir); }
        let _ = fs::rename(from, to);
    }
}

/// Plans of chats that nobody touched for 30 days go away.
fn sweep(dir: &std::path::Path) {
    let old = |p: &std::path::Path| p.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs() > 30 * 86_400).unwrap_or(false);
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().extension().map(|x| x == "json").unwrap_or(false) && old(&e.path()) { let _ = fs::remove_file(e.path()); }
    }
}

/// The stored steps. `plan.json` belongs to the whole project: a new chat in the terminal removes it. The plan of a chat
/// stays without it (until 25.12.2026 it was deleted here, so a resumed chat heard "No plan on file"). Only the nameless
/// plan is stale without it.
pub fn load(ctx: &Ctx) -> Option<Vec<Step>> {
    if chat_of(ctx).is_empty() && !ctx.root.join("plan.json").exists() {
        let _ = fs::remove_file(path(ctx));
        return None;
    }
    steps_in(&path(ctx))
}

fn steps_in(file: &std::path::Path) -> Option<Vec<Step>> {
    let v: Value = serde_json::from_str(&fs::read_to_string(file).ok()?).ok()?;
    let steps: Vec<Step> = v["steps"].as_array()?.iter().map(Step::from_json).collect();
    if steps.is_empty() { None } else { Some(steps) }
}

/// The name of the plan, as the model gave it. The cards show it above the steps.
fn title_in(file: &std::path::Path) -> String {
    fs::read_to_string(file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .map(|v| clean_title(v["title"].as_str().unwrap_or(""))).unwrap_or_default()
}

fn clean_title(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect()
}

/// Stores the plan. Without a new title the one on file stays.
fn save(ctx: &Ctx, steps: &[Step], title: Option<&str>) {
    let file = path(ctx);
    let title = title.map(clean_title).filter(|t| !t.is_empty()).unwrap_or_else(|| title_in(&file));
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
        if !file.exists() && dir.ends_with("plans") { sweep(dir); }
    }
    let mut body = json!({"steps": steps.iter().map(Step::to_json).collect::<Vec<_>>()});
    if !title.is_empty() { body["title"] = json!(title); }
    let _ = crate::fslock::write_atomic(&file, serde_json::to_string_pretty(&body).unwrap().as_bytes());
    // The flat list for the side panel and the terminal.
    let items = flat(steps, &title);
    let _ = crate::fslock::write_atomic(&ctx.root.join("plan.json"), serde_json::to_string_pretty(&items).unwrap().as_bytes());
}

fn flat(steps: &[Step], title: &str) -> Vec<Value> {
    steps.iter().map(|s| {
        let mut item = json!({"text": format!("{}: {}", s.id, s.goal), "state": s.state});
        if !title.is_empty() { item["plan_title"] = json!(title); }
        item
    }).collect()
}

/// The plan a chat goes on with, as flat items: the stored steps, else the last plan its transcript shows. None when no
/// step is open. A step the last turn closed on the screen without a `set` counts as done, so a finished plan stays away.
pub fn open_of_chat(ctx: &Ctx, id: &str) -> Option<Vec<Value>> {
    let id = clean(id);
    if id.is_empty() { return None; }
    let seen: Vec<Value> = crate::sessions::load_transcript(ctx, &id).into_iter().rev().find(|i| i["k"] == "plan")
        .and_then(|p| p["items"].as_array().cloned()).unwrap_or_default();
    let file = file_of(ctx, &id);
    let items = match steps_in(&file) {
        Some(steps) => steps.iter().zip(flat(&steps, &title_in(&file))).map(|(s, mut item)| {
            let head = format!("{}: ", s.id);
            if s.state == "doing" && seen.iter().any(|i| i["state"] == "done" && i["text"].as_str().is_some_and(|t| t.starts_with(&head))) { item["state"] = json!("done"); }
            item
        }).collect(),
        None => seen.iter().filter(|i| i["derived"] != true).map(|i| {
            // The end of a turn marks a step in work as failed or stopped. It goes on.
            let state = match i["state"].as_str().unwrap_or("") { "doing" | "failed" => "pending", s => s };
            json!({"text": i["text"], "state": state})
        }).collect::<Vec<_>>(),
    };
    items.iter().any(|i| i["state"] == "pending" || i["state"] == "doing").then_some(items)
}

/// The steps of this chat as the flat list of the side panel. None when this chat has no plan with steps.
pub fn flat_of_chat(ctx: &Ctx) -> Option<Vec<Value>> {
    if chat_of(ctx).is_empty() { None } else { load(ctx).map(|s| flat(&s, &title_in(&path(ctx)))) }
}

/// Waves of the plan: wave 1 holds the steps without needs, wave n the steps whose needs all sit in earlier waves.
/// None when the needs hold a cycle or an unknown id (see `validate`).
pub fn waves(steps: &[Step]) -> Option<Vec<Vec<String>>> {
    let ids: HashSet<&str> = steps.iter().map(|s| s.id.as_str()).collect();
    let mut level: HashMap<&str, usize> = HashMap::new();
    let mut left: Vec<&Step> = steps.iter().collect();
    while !left.is_empty() {
        let before = left.len();
        left.retain(|s| {
            if s.needs.iter().any(|n| !ids.contains(n.as_str())) { return true; }
            if s.needs.iter().all(|n| level.contains_key(n.as_str())) {
                let l = s.needs.iter().map(|n| level[n.as_str()]).max().unwrap_or(0) + 1;
                level.insert(s.id.as_str(), l);
                false
            } else { true }
        });
        if left.len() == before { return None; }
    }
    let top = level.values().copied().max().unwrap_or(0);
    let mut out = vec![Vec::new(); top];
    for s in steps { out[level[s.id.as_str()] - 1].push(s.id.clone()); }
    Some(out)
}

/// The longest path of the plan by size (S 1, M 3, L 8): the steps that set the finish time. Their ids and the total.
pub fn critical_path(steps: &[Step]) -> Option<(Vec<String>, u32)> {
    let order: Vec<String> = waves(steps)?.into_iter().flatten().collect();
    let by_id: HashMap<&str, &Step> = steps.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut best: HashMap<&str, (u32, Option<&str>)> = HashMap::new();
    for id in &order {
        let s = by_id[id.as_str()];
        let prev = s.needs.iter().map(|n| (best[n.as_str()].0, n.as_str())).max_by_key(|(w, _)| *w);
        best.insert(s.id.as_str(), (weight(&s.size) + prev.map(|p| p.0).unwrap_or(0), prev.map(|p| p.1)));
    }
    let (end, (total, _)) = best.iter().max_by(|a, b| a.1 .0.cmp(&b.1 .0).then(b.0.cmp(a.0)))?;
    let mut path = vec![end.to_string()];
    let mut cur = *end;
    while let Some(p) = best[cur].1 {
        path.push(p.to_string());
        cur = p;
    }
    path.reverse();
    Some((path, *total))
}

/// True when two path patterns name the same file or one holds the other (a folder holds its files).
fn overlap(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_end_matches('/'), b.trim_end_matches('/'));
    a == b || a.strip_prefix(b).map(|r| r.starts_with('/')).unwrap_or(false) || b.strip_prefix(a).map(|r| r.starts_with('/')).unwrap_or(false)
}

/// Steps that can run side by side (neither needs the other, directly or through others).
fn reaches(steps: &[Step]) -> HashMap<String, HashSet<String>> {
    let by_id: HashMap<&str, &Step> = steps.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut out: HashMap<String, HashSet<String>> = HashMap::new();
    for s in steps {
        let mut seen: HashSet<String> = HashSet::new();
        let mut stack: Vec<&str> = s.needs.iter().map(String::as_str).collect();
        while let Some(n) = stack.pop() {
            if seen.insert(n.to_string()) {
                if let Some(t) = by_id.get(n) { stack.extend(t.needs.iter().map(String::as_str)); }
            }
        }
        out.insert(s.id.clone(), seen);
    }
    out
}

/// Errors that stop the plan from being stored: the model repairs them and sends it again.
pub fn errors(steps: &[Step]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in steps {
        if s.id.is_empty() { out.push("a step has no id".to_string()); continue; }
        if !seen.insert(s.id.as_str()) { out.push(format!("step {}: id used twice", s.id)); }
        if s.goal.is_empty() { out.push(format!("step {}: no goal", s.id)); }
    }
    let ids: HashSet<&str> = steps.iter().map(|s| s.id.as_str()).collect();
    for s in steps {
        for n in &s.needs {
            if n == &s.id { out.push(format!("step {} needs itself", s.id)); }
            else if !ids.contains(n.as_str()) { out.push(format!("step {} needs {}, which does not exist", s.id, n)); }
        }
    }
    if out.is_empty() && waves(steps).is_none() {
        out.push(format!("cycle: {}", cycle_of(steps).unwrap_or_else(|| "the needs loop".to_string())));
    }
    out
}

fn cycle_of(steps: &[Step]) -> Option<String> {
    let by_id: HashMap<&str, &Step> = steps.iter().map(|s| (s.id.as_str(), s)).collect();
    fn walk<'a>(id: &'a str, by_id: &HashMap<&'a str, &'a Step>, stack: &mut Vec<&'a str>, done: &mut HashSet<&'a str>) -> Option<Vec<&'a str>> {
        if let Some(i) = stack.iter().position(|s| *s == id) {
            let mut c: Vec<&str> = stack[i..].to_vec();
            c.push(id);
            return Some(c);
        }
        if !done.insert(id) { return None; }
        stack.push(id);
        for n in &by_id.get(id)?.needs {
            if let Some(c) = walk(n.as_str(), by_id, stack, done) { return Some(c); }
        }
        stack.pop();
        None
    }
    let mut done = HashSet::new();
    for s in steps {
        if let Some(c) = walk(s.id.as_str(), &by_id, &mut Vec::new(), &mut done) { return Some(c.join(" > ")); }
    }
    None
}

/// Problems that do not stop the plan but must be repaired: a missing check, parallel steps with one file, steps that
/// are too big, steps that are too small.
pub fn advice(steps: &[Step]) -> Vec<String> {
    let mut out = Vec::new();
    for s in steps {
        if s.check.is_empty() { out.push(format!("step {} has no check: give a command or a result you can observe", s.id)); }
    }
    // Two steps that can run side by side and write the same file.
    let reach = reaches(steps);
    for (i, a) in steps.iter().enumerate() {
        for b in &steps[i + 1..] {
            if reach[&a.id].contains(&b.id) || reach[&b.id].contains(&a.id) { continue; }
            if a.exec == "person" || b.exec == "person" { continue; }
            if let Some((fa, _)) = a.files.iter().flat_map(|x| b.files.iter().map(move |y| (x, y))).find(|(x, y)| overlap(x, y)) {
                out.push(format!("steps {} and {} can run in parallel and both touch {}: let {} need {}, or split the files", a.id, b.id, fa, b.id, a.id));
            }
        }
    }
    for s in steps {
        if s.size == "L" {
            out.push(format!("step {} is size L: split it by file or by checkable result into parts of size M or S{}", s.id, hint_split(s)));
        } else if s.files.len() > MAX_FILES {
            out.push(format!("step {} names {} files (limit {}): split it{}", s.id, s.files.len(), MAX_FILES, hint_split(s)));
        } else if let Some(parts) = verb_parts(&s.goal).filter(|p| p.len() >= 2) {
            out.push(format!("step {} holds {} verbs: split into \"{}\"", s.id, parts.len(), parts.join("\" and \"")));
        }
    }
    // A step of size S with one file and one need, on the same executor as the need, is smaller than a tool call.
    let by_id: HashMap<&str, &Step> = steps.iter().map(|s| (s.id.as_str(), s)).collect();
    for s in steps {
        if s.size == "S" && s.files.len() <= 1 && s.needs.len() == 1 && s.exec == "main" {
            let Some(p) = by_id.get(s.needs[0].as_str()) else { continue };
            let users = steps.iter().filter(|t| t.needs.contains(&p.id)).count();
            if p.exec == "main" && p.phase == s.phase && users == 1 {
                out.push(format!("step {} is smaller than a tool call: merge it into {}", s.id, p.id));
            }
        }
    }
    out
}

fn hint_split(s: &Step) -> String {
    let mut groups: BTreeMap<String, usize> = BTreeMap::new();
    for f in &s.files {
        let dir = f.rsplit_once('/').map(|(d, _)| d).unwrap_or(".").to_string();
        *groups.entry(dir).or_default() += 1;
    }
    if groups.len() > 1 {
        let parts: Vec<String> = groups.iter().map(|(d, n)| format!("{} ({})", d, n)).collect();
        format!(". By folder: {}", parts.join(", "))
    } else { String::new() }
}

/// The clauses of a goal that each start with a verb of the list; None when fewer than two clauses do.
fn verb_parts(goal: &str) -> Option<Vec<String>> {
    let norm = goal.replace(" and then ", " | ").replace(" then ", " | ").replace(", and ", " | ").replace(" and ", " | ").replace(';', " | ").replace(", ", " | ");
    let parts: Vec<String> = norm.split('|').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect();
    let verbs: Vec<&String> = parts.iter().filter(|p| {
        let first = p.split_whitespace().next().unwrap_or("").to_lowercase();
        VERBS.contains(&first.as_str())
    }).collect();
    let distinct: HashSet<String> = verbs.iter().map(|p| p.split_whitespace().next().unwrap_or("").to_lowercase()).collect();
    if verbs.len() >= 2 && distinct.len() >= 2 { Some(verbs.into_iter().cloned().collect()) } else { None }
}

fn ready(steps: &[Step]) -> Vec<&Step> {
    let done: HashSet<&str> = steps.iter().filter(|s| matches!(s.state.as_str(), "done" | "skipped")).map(|s| s.id.as_str()).collect();
    steps.iter().filter(|s| matches!(s.state.as_str(), "pending" | "doing" | "failed") && s.needs.iter().all(|n| done.contains(n.as_str()))).collect()
}

fn line(s: &Step) -> String {
    let mut t = format!("{} [{} {}] {}", s.id, s.size, s.exec, s.goal);
    if !s.files.is_empty() { t.push_str(&format!(" | files {}", s.files.join(","))); }
    if !s.needs.is_empty() { t.push_str(&format!(" | needs {}", s.needs.join(","))); }
    if !s.check.is_empty() { t.push_str(&format!(" | check {}", s.check)); }
    if !s.note.is_empty() { t.push_str(&format!(" | note {}", s.note)); }
    t
}

fn counts(steps: &[Step]) -> String {
    let done = steps.iter().filter(|s| matches!(s.state.as_str(), "done" | "skipped")).count();
    format!("{}/{} done", done, steps.len())
}

fn summary(steps: &[Step]) -> String {
    let mut out = String::new();
    if let Some(w) = waves(steps) {
        let parts: Vec<String> = w.iter().enumerate().map(|(i, ids)| format!("{}: {}", i + 1, ids.join(","))).collect();
        out.push_str(&format!("waves {}\n", parts.join(" | ")));
    }
    if let Some((p, total)) = critical_path(steps) {
        out.push_str(&format!("critical {} (weight {})\n", p.join(" > "), total));
    }
    out
}

/// The open steps that can start now, one line each.
fn open_text(steps: &[Step]) -> String {
    let r = ready(steps);
    if steps.iter().all(|s| matches!(s.state.as_str(), "done" | "skipped")) { return "plan complete".to_string(); }
    if r.is_empty() { return "no step is ready: all open steps wait for a failed or running step".to_string(); }
    r.iter().map(|s| line(s)).collect::<Vec<_>>().join("\n")
}

/// The one line the compaction adds, so a long plan is found again after the transcript was cut. Empty without a plan.
pub fn compact_note(ctx: &Ctx) -> String {
    let Some(steps) = load(ctx) else { return String::new() };
    let open: Vec<&str> = ready(&steps).iter().map(|s| s.id.as_str()).collect();
    format!("\nPlan on file: {}; ready: {}. Call plan with show true for the open steps.", counts(&steps), if open.is_empty() { "none".to_string() } else { open.join(",") })
}

/// The largest set of steps that share no file (greedy, in the given order).
fn disjoint(steps: &[&Step]) -> usize {
    let mut used: Vec<&str> = Vec::new();
    let mut n = 0;
    for s in steps {
        if s.files.iter().any(|f| used.iter().any(|t| overlap(f, t))) { continue; }
        used.extend(s.files.iter().map(String::as_str));
        n += 1;
    }
    n
}

/// The host and port of an address, with the default port of the scheme. None for an empty address.
fn socket_of(base: &str) -> Option<String> {
    let base = base.trim();
    let (port, rest) = match base.strip_prefix("https://") {
        Some(r) => (443, r),
        None => (80, base.strip_prefix("http://").unwrap_or(base)),
    };
    let authority = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?;
    if authority.is_empty() {
        return None;
    }
    let has_port = match authority.rfind(']') {
        Some(i) => authority[i..].contains(':'),
        None => authority.contains(':'),
    };
    Some(if has_port { authority.to_string() } else { format!("{}:{}", authority, port) })
}

/// True when the address accepts a connection within 300 ms in total.
fn reachable(base: &str) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let Some(addr) = socket_of(base) else { return false };
    let Ok(addrs) = addr.to_socket_addrs() else { return false };
    let start = std::time::Instant::now();
    for a in addrs {
        let left = std::time::Duration::from_millis(300).saturating_sub(start.elapsed());
        if left.is_zero() { break; }
        if TcpStream::connect_timeout(&a, left).is_ok() { return true; }
    }
    false
}

/// The pre-flight of a new plan: at most five short lines of advice, from code only (no model call). It names the
/// workflow, the team, the number of agents, the local models and the KI-Cortex directives.
pub fn preflight(ctx: &Ctx, steps: &[Step]) -> String {
    let mut lines = Vec::new();
    // A goal or a check that repeats in three or more steps is a workflow.
    let repeats = |key: fn(&Step) -> String| {
        let mut seen: HashMap<String, usize> = HashMap::new();
        for s in steps {
            let k = key(s);
            if !k.is_empty() { *seen.entry(k).or_default() += 1; }
        }
        seen.values().any(|n| *n >= 3)
    };
    let repeated = repeats(|s| s.goal.trim().to_lowercase()) || repeats(|s| s.check.trim().to_lowercase());
    lines.push(if repeated { "workflow: a goal or check repeats in 3 or more steps; advise workflow_new".to_string() } else { "workflow: not needed".to_string() });
    // Two or more steps that can start now and share no file are a team.
    let ready_now: Vec<&Step> = ready(steps);
    let team = disjoint(&ready_now);
    lines.push(if team >= 2 { format!("team: {} ready steps share no file; advise agents_spawn or team_create", team) } else { "team: one agent is enough".to_string() });
    // The best number is the largest wave of steps without a shared file, at most the parallel limit.
    let best = waves(steps).unwrap_or_default().iter()
        .map(|ids| { let w: Vec<&Step> = steps.iter().filter(|s| ids.contains(&s.id)).collect(); disjoint(&w) })
        .max().unwrap_or(1);
    let limit = crate::agents::parallel_limit(ctx, best, false);
    lines.push(format!("agents: best {} at once (largest wave without a shared file; limit {})", best.min(limit), limit));
    // Local models: an address on this PC, checked for at most 300 ms.
    let mut local: Vec<String> = Vec::new();
    let mut stopped = false;
    for slot in crate::agents::model_slots(ctx) {
        let Some(m) = crate::agents::slot_model(ctx, &slot) else { continue };
        let kind = m["kind"].as_str().unwrap_or("claude-cli");
        let base = m["base_url"].as_str().unwrap_or("");
        if matches!(kind, "claude-cli" | "anthropic") || !crate::agents::is_local_base(base) { continue; }
        let up = reachable(base);
        stopped |= !up;
        local.push(format!("{} {} {}", slot, m["model"].as_str().unwrap_or(""), if up { "running" } else { "stopped" }));
    }
    lines.push(if local.is_empty() {
        "local models: none on this PC".to_string()
    } else if stopped {
        format!("local models: {}; ask the person with ask_user before starting it", local.join(", "))
    } else {
        format!("local models: {}", local.join(", "))
    });
    let cortex = crate::tools::active_cortex_directives();
    lines.push(if cortex.trim().is_empty() { "KI-Cortex: none".to_string() } else { "KI-Cortex: active".to_string() });
    lines.join("\n")
}

/// The tool `plan`. `steps` writes the plan, `set` changes the state of steps by id, `show` lists the open steps, and
/// `items` is the flat list of the old form.
pub fn tool(ctx: &Ctx, a: &Value) -> String {
    if let Some(new) = a["steps"].as_array().filter(|x| !x.is_empty()) {
        let old = load(ctx).unwrap_or_default();
        let mut steps: Vec<Step> = new.iter().map(Step::from_json).collect();
        // A step that keeps its id keeps its state: a revised plan does not forget what is done.
        for s in &mut steps {
            if a["steps"].as_array().map(|l| l.iter().any(|x| x["id"].as_str().map(str::trim) == Some(&s.id) && x["state"].is_null())).unwrap_or(false) {
                if let Some(o) = old.iter().find(|o| o.id == s.id) { s.state = o.state.clone(); }
            }
        }
        let errs = errors(&steps);
        if !errs.is_empty() {
            return format!("NOT stored. {}", errs.join(". "));
        }
        // A plan that shares no step with the one before is another plan: the old name does not fit it.
        let same = steps.iter().any(|s| old.iter().any(|o| o.id == s.id && o.goal == s.goal));
        if !same { let _ = fs::remove_file(path(ctx)); }
        save(ctx, &steps, a["title"].as_str());
        let phases: HashSet<&str> = steps.iter().map(|s| s.phase.as_str()).filter(|p| !p.is_empty()).collect();
        let mut out = format!("plan stored: {} steps{}. {}\n{}", steps.len(),
                              if phases.is_empty() { String::new() } else { format!(" in {} phases", phases.len()) }, counts(&steps), summary(&steps));
        let mut adv = advice(&steps);
        let reach = reaches(&steps);
        for s in &steps {
            let peers = steps.iter().filter(|o| o.id != s.id && !reach[&s.id].contains(&o.id) && !reach[&o.id].contains(&s.id)).count();
            let h = crate::delegate::step_hint(ctx, s, peers);
            if !h.is_empty() { adv.push(h); }
        }
        if !adv.is_empty() { out.push_str(&format!("fix: {}\n", adv.join("; "))); }
        out.push_str(&format!("ready:\n{}", open_text(&steps)));
        if steps.len() >= 2 {
            out.push_str(&format!("\n{}", preflight(ctx, &steps)));
        }
        return out;
    }
    if let Some(sets) = a["set"].as_array().filter(|x| !x.is_empty()) {
        let Some(mut steps) = load(ctx) else { return "NOT changed. No plan on file: write it first with steps.".to_string() };
        let mut bad = Vec::new();
        for u in sets {
            let id = u["id"].as_str().unwrap_or("").trim();
            match steps.iter_mut().find(|s| s.id == id) {
                Some(s) => {
                    if let Some(st) = u["state"].as_str() { s.state = norm_state(st); }
                    if let Some(n) = u["note"].as_str() { s.note = n.trim().chars().take(200).collect(); }
                }
                // Work that comes up during a run: a new id with a goal goes to the end, the rest stays as it is.
                None if !id.is_empty() && !u["goal"].as_str().unwrap_or("").trim().is_empty() => steps.push(Step::from_json(u)),
                None => bad.push(id.to_string()),
            }
        }
        let errs = errors(&steps);
        if bad.is_empty() && !errs.is_empty() {
            return format!("NOT changed. {}", errs.join(". "));
        }
        if !bad.is_empty() {
            let known: Vec<&str> = steps.iter().map(|s| s.id.as_str()).collect();
            return format!("NOT changed. No step {}. Ids on file: {}. A new step needs an id and a goal", bad.join(", "), known.join(","));
        }
        save(ctx, &steps, a["title"].as_str());
        return format!("{}\n{}", counts(&steps), open_text(&steps));
    }
    if a["show"].as_bool().unwrap_or(false) {
        let Some(steps) = load(ctx) else { return "no plan on file".to_string() };
        let open: Vec<String> = steps.iter().filter(|s| !matches!(s.state.as_str(), "done" | "skipped")).map(line).collect();
        return format!("{}\n{}{}", counts(&steps), summary(&steps), if open.is_empty() { "plan complete".to_string() } else { format!("open:\n{}", open.join("\n")) });
    }
    // The old form: the whole flat list. It replaces the rich plan.
    if !a["items"].is_array() {
        return "NOT changed. Give steps (the whole plan), set (states by id), show: true, or items (a flat list).".to_string();
    }
    let _ = fs::remove_file(path(ctx));
    crate::tools::plan(ctx, &a["items"])
}

/// The size of a task in steps and the verdict whether a plan is worth its tokens: never for 1 to 3 calls.
pub fn worth_planning(expected_calls: usize) -> bool {
    expected_calls > 3
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(name: &str) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-plan-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Ctx { root, cfg: json!({}) }
    }

    fn big() -> Value {
        json!({"steps": [
            {"id": "a", "phase": "1 map", "goal": "read the parser", "files": ["src/p.rs"], "check": "outline printed", "size": "S", "exec": "scout"},
            {"id": "b", "phase": "2 build", "goal": "add the flag", "files": ["src/cli.rs"], "needs": ["a"], "check": "cargo test cli", "size": "M"},
            {"id": "c", "phase": "2 build", "goal": "add the config key", "files": ["src/cfg.rs"], "needs": ["a"], "check": "cargo test cfg", "size": "M", "exec": "worker"},
            {"id": "d", "phase": "3 close", "goal": "docs", "files": ["docs/CLI.md"], "needs": ["b", "c"], "check": "grep flag docs/CLI.md", "size": "S"}
        ]})
    }

    #[test]
    fn waves_and_the_critical_path_come_from_the_needs() {
        let c = ctx("waves");
        let said = tool(&c, &big());
        assert!(said.starts_with("plan stored: 4 steps in 3 phases"), "{}", said);
        assert!(said.contains("waves 1: a | 2: b,c | 3: d"), "{}", said);
        assert!(said.contains("critical a > b > d") || said.contains("critical a > c > d"), "{}", said);
        assert!(said.contains("ready:\na [S scout]"), "{}", said);
        assert!(said.contains("step c as worker: a change of 1 or 2 files"), "the routing hint comes with the plan: {}", said);
        assert!(!said.contains("cycle") && !said.contains("no check"), "{}", said);
    }

    #[test]
    fn a_change_sends_an_id_and_gets_only_the_ready_steps_back() {
        let c = ctx("set");
        tool(&c, &big());
        let said = tool(&c, &json!({"set": [{"id": "a", "state": "done"}]}));
        assert!(said.starts_with("1/4 done") && said.contains("b [M main]") && said.contains("c [M worker]") && !said.contains("d ["), "{}", said);
        assert!(!said.contains("read the parser"), "a finished step does not come back: {}", said);
        // the panel list follows
        let flat = crate::tools::read_plan_items(&c);
        assert_eq!(flat.len(), 4);
        assert_eq!(flat[0]["state"], "done");
        let miss = tool(&c, &json!({"set": [{"id": "zz", "state": "done"}]}));
        assert!(miss.starts_with("NOT changed. No step zz. Ids on file: a,b,c,d"), "{}", miss);
        tool(&c, &json!({"set": [{"id": "b", "state": "done"}, {"id": "c", "state": "done"}, {"id": "d", "state": "done"}]}));
        assert!(tool(&c, &json!({"show": true})).contains("plan complete"));
    }

    #[test]
    fn the_plan_survives_a_reload_and_a_cleared_panel_clears_it() {
        let c = ctx("persist");
        tool(&c, &big());
        tool(&c, &json!({"set": [{"id": "a", "state": "done"}]}));
        assert_eq!(load(&c).unwrap()[0].state, "done");
        assert!(compact_note(&c).contains("1/4 done") && compact_note(&c).contains("ready: b,c"), "{}", compact_note(&c));
        fs::remove_file(c.root.join("plan.json")).unwrap();
        assert!(load(&c).is_none() && compact_note(&c).is_empty());
    }

    #[test]
    fn the_plan_of_a_chat_outlives_plan_json_and_goes_on_while_a_step_is_open() {
        let c = Ctx { cfg: json!({"_session": "api-7"}), ..ctx("outlives") };
        assert!(open_of_chat(&c, "api-7").is_none());
        tool(&c, &big());
        fs::remove_file(c.root.join("plan.json")).unwrap();          // another chat was started in the terminal
        assert!(tool(&c, &json!({"set": [{"id": "a", "state": "done"}, {"id": "b", "state": "doing"}]})).starts_with("1/4 done"));
        fs::remove_file(c.root.join("plan.json")).unwrap();
        let open = open_of_chat(&c, "api-7").unwrap();
        assert_eq!((open.len(), &open[0]["state"], &open[1]["state"]), (4, &json!("done"), &json!("doing")));
        assert!(open_of_chat(&c, "api-8").is_none(), "another chat");
        // The turn ended well and the screen closed the step in work; the model never said so.
        crate::sessions::save_transcript(&c, "api-7", &[json!({"k": "plan", "items": [{"text": open[1]["text"], "state": "done"}]})]);
        tool(&c, &json!({"set": [{"id": "c", "state": "done"}, {"id": "d", "state": "done"}]}));
        assert!(open_of_chat(&c, "api-7").is_none(), "nothing is open");
        // A flat list is only in the transcript.
        crate::sessions::save_transcript(&c, "api-9", &[json!({"k": "plan", "items": [{"text": "Read", "state": "done"}, {"text": "Write", "state": "failed"}]})]);
        assert_eq!(open_of_chat(&c, "api-9").unwrap()[1], json!({"text": "Write", "state": "pending"}));
        crate::sessions::save_transcript(&c, "api-9", &[json!({"k": "plan", "items": [{"text": "Runs ls", "state": "failed", "derived": true}]})]);
        assert!(open_of_chat(&c, "api-9").is_none(), "a derived list is no plan");
    }

    #[test]
    fn the_name_of_a_plan_stays_until_another_plan_comes() {
        let c = ctx("title");
        let name = |c: &Ctx| steps_in(&path(c)).map(|s| flat(&s, &title_in(&path(c)))[0]["plan_title"].clone());
        tool(&c, &json!({"title": "  Login\n reparieren ", "steps": [{"id": "a", "goal": "read"}]}));
        assert_eq!(name(&c), Some(json!("Login reparieren")));
        tool(&c, &json!({"set": [{"id": "a", "state": "done"}, {"id": "b", "goal": "docs"}]}));
        assert_eq!(name(&c), Some(json!("Login reparieren")));
        tool(&c, &json!({"steps": [{"id": "x", "goal": "something else"}]}));
        assert_eq!(name(&c), Some(Value::Null));
    }

    #[test]
    fn a_new_chat_starts_its_plan_from_zero_and_two_chats_do_not_mix() {
        let one = Ctx { cfg: json!({"_session": "api-1"}), ..ctx("chats") };
        let two = Ctx { cfg: json!({"_session": "api-2"}), root: one.root.clone() };
        tool(&one, &big());
        tool(&one, &json!({"set": [{"id": "a", "state": "done"}]}));
        assert!(compact_note(&two).is_empty(), "the plan of another chat is no context of this one");
        assert!(tool(&two, &json!({"set": [{"id": "a", "state": "done"}]})).starts_with("NOT changed. No plan on file"));
        assert!(tool(&two, &big()).contains("0/4 done"), "the same ids in a new chat are new steps");
        assert_eq!(crate::tools::read_plan_items(&one)[0]["state"], "done");
        assert_eq!(crate::tools::read_plan_items(&two)[0]["state"], "pending");
        crate::permissions::carry_session(&one, "api-1", "claude-9");
        let moved = Ctx { cfg: json!({"_session": "claude-9"}), root: one.root.clone() };
        assert_eq!(load(&moved).unwrap()[0].state, "done", "the plan goes on with the chat");
        assert!(load(&one).is_none());
        // The first turn of the claude command has no name yet.
        let nameless = Ctx { cfg: json!({}), root: one.root.clone() };
        let began = std::time::SystemTime::now() - std::time::Duration::from_secs(1);
        tool(&nameless, &big());
        adopt(&nameless, "claude-10", began + std::time::Duration::from_secs(60));
        assert!(load(&nameless).is_some(), "an older plan stays where it is");
        adopt(&nameless, "claude-10", began);
        assert!(load(&nameless).is_none());
        assert_eq!(load(&Ctx { cfg: json!({"_session": "claude-10"}), root: one.root.clone() }).unwrap().len(), 4);
    }

    #[test]
    fn a_revised_plan_keeps_the_state_of_a_step_with_the_same_id() {
        let c = ctx("revise");
        tool(&c, &big());
        tool(&c, &json!({"set": [{"id": "a", "state": "done"}]}));
        let mut again = big();
        again["steps"][1]["goal"] = json!("add the flag and the alias");
        tool(&c, &again);
        assert_eq!(load(&c).unwrap()[0].state, "done");
    }

    #[test]
    fn a_cycle_an_unknown_id_and_a_double_id_stop_the_plan_with_exact_messages() {
        let c = ctx("errors");
        let mut p = big();
        p["steps"][0]["needs"] = json!(["d"]);
        let said = tool(&c, &p);
        assert!(said.starts_with("NOT stored. cycle: ") && said.contains(" > "), "{}", said);
        assert!(load(&c).is_none());
        let said = tool(&c, &json!({"steps": [{"id": "x", "goal": "g", "needs": ["nope"]}, {"id": "x", "goal": "h"}]}));
        assert!(said.contains("step x needs nope, which does not exist") && said.contains("step x: id used twice"), "{}", said);
    }

    #[test]
    fn missing_checks_parallel_writes_big_steps_and_tiny_steps_are_named() {
        let steps: Vec<Step> = [
            json!({"id": "a", "goal": "map", "files": ["src/a.rs"], "check": "x", "size": "M"}),
            json!({"id": "b", "goal": "change the module", "files": ["src/x.rs"], "needs": ["a"], "check": "t", "size": "M"}),
            json!({"id": "c", "goal": "change the module tests", "files": ["src"], "needs": ["a"], "size": "M"}),
            json!({"id": "d", "goal": "rewrite everything", "files": ["a/1.rs", "b/2.rs"], "needs": ["b", "c"], "check": "t", "size": "L"}),
            json!({"id": "e", "goal": "add the flag, update the docs and test it", "check": "t", "needs": ["d"]}),
            json!({"id": "f", "goal": "tweak", "files": ["z.rs"], "check": "t", "size": "S", "needs": ["e"]}),
            json!({"id": "g", "goal": "wide", "files": ["a","b","c","d","e","f"], "check": "t"}),
        ].iter().map(Step::from_json).collect();
        let adv = advice(&steps).join("\n");
        assert!(adv.contains("step c has no check"), "{}", adv);
        assert!(adv.contains("steps b and c can run in parallel and both touch src/x.rs"), "{}", adv);
        assert!(adv.contains("step d is size L") && adv.contains("By folder: a (1), b (1)"), "{}", adv);
        assert!(adv.contains("step e holds 3 verbs") || adv.contains("step e holds 2 verbs"), "{}", adv);
        assert!(adv.contains("step f is smaller than a tool call: merge it into e"), "{}", adv);
        assert!(adv.contains("step g names 6 files (limit 5)"), "{}", adv);
    }

    fn steps_of(v: Value) -> Vec<Step> {
        v.as_array().unwrap().iter().map(Step::from_json).collect()
    }

    #[test]
    fn a_new_id_with_a_goal_adds_a_step_and_the_old_states_stay() {
        let c = ctx("add");
        tool(&c, &big());
        tool(&c, &json!({"set": [{"id": "a", "state": "done"}]}));
        let said = tool(&c, &json!({"set": [{"id": "b", "state": "doing"}, {"id": "e", "goal": "grey the send button while words come in"}]}));
        assert!(!said.starts_with("NOT"), "{}", said);
        let now = load(&c).unwrap();
        assert_eq!(now.iter().map(|s| format!("{}:{}", s.id, s.state)).collect::<Vec<_>>(), ["a:done", "b:doing", "c:pending", "d:pending", "e:pending"]);
        assert!(tool(&c, &json!({"set": [{"id": "f", "state": "doing"}]})).starts_with("NOT changed. No step f."), "without a goal it is a wrong id");
        assert_eq!(load(&c).unwrap().len(), 5);
    }

    #[test]
    fn preflight_for_one_step_gives_no_advice_on_a_set_or_show() {
        let c = ctx("pre-one");
        let one = steps_of(json!([{"id": "a", "goal": "read the parser", "files": ["src/p.rs"], "check": "outline printed"}]));
        let p = preflight(&c, &one);
        assert_eq!(p.lines().count(), 5, "{}", p);
        assert!(p.contains("workflow: not needed") && p.contains("team: one agent is enough") && p.contains("agents: best 1"), "{}", p);
        assert!(p.contains("local models: none on this PC") && p.contains("KI-Cortex:"), "{}", p);
        let said = tool(&c, &json!({"steps": [{"id": "a", "goal": "read the parser", "check": "outline printed"}]}));
        assert!(!said.contains("workflow:"), "a plan of one step gets no pre-flight: {}", said);
        assert!(!tool(&c, &json!({"show": true})).contains("workflow:"));
    }

    #[test]
    fn preflight_for_parallel_steps_advises_a_team_and_counts_the_wave() {
        let c = ctx("pre-par");
        let steps = json!([
            {"id": "a", "goal": "map the parser", "files": ["src/p.rs"], "check": "t1"},
            {"id": "b", "goal": "map the cli", "files": ["src/cli.rs"], "check": "t2"}
        ]);
        let p = preflight(&c, &steps_of(steps.clone()));
        assert!(p.contains("team: 2 ready steps share no file; advise agents_spawn or team_create"), "{}", p);
        assert!(p.contains("agents: best 2 at once"), "{}", p);
        let said = tool(&c, &json!({"steps": steps}));
        assert!(said.contains("\nworkflow: not needed") && said.contains("agents: best 2"), "{}", said);
        // a change of state gets no pre-flight
        let set = tool(&c, &json!({"set": [{"id": "a", "state": "done"}]}));
        assert!(!set.contains("workflow:"), "{}", set);
    }

    #[test]
    fn preflight_for_steps_that_share_a_file_runs_one_agent() {
        let c = ctx("pre-shared");
        let two = steps_of(json!([
            {"id": "a", "goal": "change the parser", "files": ["src/x.rs"], "check": "t1"},
            {"id": "b", "goal": "change the parser tests", "files": ["src/x.rs"], "check": "t2"}
        ]));
        let p = preflight(&c, &two);
        assert!(p.contains("team: one agent is enough") && p.contains("agents: best 1 at once"), "{}", p);
    }

    #[test]
    fn preflight_advises_a_workflow_when_a_goal_repeats_three_times() {
        let c = ctx("pre-flow");
        let three = steps_of(json!([
            {"id": "a", "goal": "run the check", "files": ["a.rs"], "check": "t1"},
            {"id": "b", "goal": "Run the check", "files": ["b.rs"], "check": "t2"},
            {"id": "c", "goal": "run the check ", "files": ["c.rs"], "check": "t3"}
        ]));
        assert!(preflight(&c, &three).contains("advise workflow_new"), "{}", preflight(&c, &three));
    }

    #[test]
    fn a_stopped_local_model_is_named_and_the_person_is_asked() {
        let mut c = ctx("pre-stop");
        // a port that was just free: nothing listens on it now
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        c.cfg = json!({"main": {"kind": "openai", "base_url": format!("http://127.0.0.1:{}/v1", port), "model": "qwen3:8b", "api_key_env": ""}});
        let two = steps_of(json!([{"id": "a", "goal": "x one", "files": ["a.rs"], "check": "t"}, {"id": "b", "goal": "y two", "files": ["b.rs"], "check": "t"}]));
        let p = preflight(&c, &two);
        assert!(p.contains("local models: main qwen3:8b stopped; ask the person with ask_user before starting it"), "{}", p);
    }

    #[test]
    fn a_running_local_model_is_named_without_a_question() {
        let mut c = ctx("pre-run");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        c.cfg = json!({"main": {"kind": "openai", "base_url": format!("http://127.0.0.1:{}/v1", port), "model": "qwen3:8b", "api_key_env": ""}});
        let two = steps_of(json!([{"id": "a", "goal": "x one", "files": ["a.rs"], "check": "t"}, {"id": "b", "goal": "y two", "files": ["b.rs"], "check": "t"}]));
        let p = preflight(&c, &two);
        assert!(p.contains("local models: main qwen3:8b running") && !p.contains("ask the person"), "{}", p);
        drop(listener);
    }

    #[test]
    fn steps_that_need_each_other_may_share_a_file() {
        let steps: Vec<Step> = [
            json!({"id": "a", "goal": "x", "files": ["f.rs"], "check": "t"}),
            json!({"id": "b", "goal": "y", "files": ["f.rs"], "needs": ["a"], "check": "t"}),
        ].iter().map(Step::from_json).collect();
        assert!(advice(&steps).is_empty(), "{:?}", advice(&steps));
    }

    #[test]
    fn a_call_without_content_leaves_the_plan_as_it_is() {
        let c = ctx("empty-call");
        tool(&c, &json!({"steps": [{"id": "a", "goal": "read the file"}, {"id": "b", "goal": "write the answer", "needs": ["a"]}]}));
        let before = load(&c).unwrap().len();
        for a in [json!({}), json!({"set": []}), json!({"show": false})] { assert!(tool(&c, &a).starts_with("NOT changed"), "{}", a); }
        assert_eq!(load(&c).unwrap().len(), before);
    }

    #[test]
    fn the_old_flat_list_still_works_and_replaces_the_rich_plan() {
        let c = ctx("legacy");
        tool(&c, &big());
        let said = tool(&c, &json!({"items": [{"text": "one", "state": "doing"}]}));
        assert!(said.starts_with("plan stored: 1 steps"), "{}", said);
        assert!(load(&c).is_none());
    }
}
