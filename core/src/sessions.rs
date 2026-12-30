//! The list of past conversations. Every turn updates one entry in `sessions.json`, so a conversation can go on
//! later with `penelope chat --resume N`. The claude command keeps the messages of its sessions itself. For an HTTP
//! endpoint the messages lie in `sessions/ID.history.json`.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::fs;

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Seconds since 1970 as `2026-11-24 16:40`, in UTC.
pub fn stamp(secs: u64) -> String {
    let (days, rest) = ((secs / 86400) as i64, secs % 86400);
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02} {:02}:{:02}", y, m, d, rest / 3600, rest % 3600 / 60)
}

/// The same in the time zone of this computer, for a person. The offset is the one of now, so a time from the other
/// half of the year can be one hour off.
pub fn stamp_local(secs: u64) -> String {
    stamp(secs.saturating_add_signed(crate::platform::utc_offset()))
}

/// Sets one boolean field of a stored session to true, without changing its place in the list.
pub fn set_flag(ctx: &Ctx, id: &str, key: &str) -> Result<(), String> {
    update(ctx, |all| match all.iter_mut().find(|s| s["id"].as_str() == Some(id)) {
        Some(entry) if entry[key] != json!(true) => {
            entry[key] = json!(true);
            true
        }
        _ => false,
    })
}

/// The list of sessions. A missing file is an empty list. A file that is no JSON list is copied to `sessions.json.bak`
/// and answered with an error: nothing may write over it until a person looks at it.
fn load_checked(ctx: &Ctx) -> Result<Vec<Value>, String> {
    let path = ctx.root.join("sessions.json");
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(_) => return Ok(Vec::new()),
    };
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Vec::new());
    }
    // A file that is no UTF-8 is no list either; it is kept like any other unreadable list.
    match serde_json::from_slice::<Vec<Value>>(&bytes) {
        Ok(mut list) => {
            list.iter_mut().for_each(|e| { count_new_input(e); correct_cache_price(ctx, e); });
            Ok(list)
        }
        Err(e) => {
            let bak = ctx.root.join("sessions.json.bak");
            let _ = fs::write(&bak, &bytes);
            Err(format!("sessions.json cannot be read ({}). A copy is in {}. The file is left as it is: repair it or delete it, then the next turn writes a new list.",
                        e, bak.display()))
        }
    }
}

/// `in` counts new input, `cached` the cache reads. Until 25.12.2026 `in` held both for every provider but the claude
/// command, so one session showed 12.6 million tokens in one place and 0.2 million in the other. An entry of that time
/// has no `in_new`; it held both when `in` is at least as large as `cached`. Chats of the claude command (their ids do
/// not start with `api-`) always counted apart.
fn count_new_input(entry: &mut Value) {
    if entry["in_new"] == json!(true) || !entry.is_object() { return; }
    let endpoint = entry["id"].as_str().is_some_and(|id| id.starts_with("api-"));
    if let (Some(all), Some(cached)) = (entry["in"].as_u64(), entry["cached"].as_u64()) {
        if endpoint && cached > 0 && all >= cached { entry["in"] = json!(all - cached); }
    }
    entry["in_new"] = json!(true);
}

/// Until 26.12.2026 a cache read of DeepSeek was priced at a tenth of the input, its list says a fiftieth. The euro of a
/// chat is a stored number, so an entry of that time is corrected once. What is above the price of its own tokens came
/// from subagents. An entry whose euro is below that price ran on another model and stays, and so does one whose model
/// is stored nowhere.
fn correct_cache_price(ctx: &Ctx, entry: &mut Value) {
    if entry["cache_priced"] == json!(true) || !entry.is_object() { return; }
    entry["cache_priced"] = json!(true);
    let id = entry["id"].as_str().unwrap_or("").to_string();
    let n = |k: &str| entry[k].as_u64().unwrap_or(0);
    let (Some(eur), true) = (entry["eur"].as_f64(), id.starts_with("api-") && n("cached") > 0) else { return };
    let Some(model) = entry["model"]["model"].as_str().map(str::to_string).or_else(|| history_model(ctx, &id)).filter(|m| m.contains("deepseek")) else { return };
    let Some(then) = crate::cost::euro_for(ctx, &model, n("in") + n("cached") / 10, n("out")) else { return };
    if eur < then * 0.99 { return; }
    let helpers = (eur - then).max(0.0);
    entry["eur"] = json!(crate::cost::euro_for_cached(ctx, &model, n("in"), n("out"), n("cached")) + helpers);
    entry["helpers_eur"] = json!(helpers);
}

fn load(ctx: &Ctx) -> Vec<Value> {
    load_checked(ctx).unwrap_or_default()
}

/// Reads the list under the lock `sessions.lock`, lets `f` change it and writes it back atomically. A list that cannot
/// be read is not replaced: the call returns the error and writes nothing.
fn update(ctx: &Ctx, f: impl FnOnce(&mut Vec<Value>) -> bool) -> Result<(), String> {
    let _ = fs::create_dir_all(&ctx.root);
    let _lock = crate::fslock::Lock::take(&ctx.root, "sessions.lock")?;
    let mut all = load_checked(ctx)?;
    if !f(&mut all) {
        return Ok(());
    }
    all.iter_mut().filter(|s| s.is_object()).for_each(|s| { s["in_new"] = json!(true); s["cache_priced"] = json!(true); });
    let text = serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?;
    crate::fslock::write_atomic(&ctx.root.join("sessions.json"), text.as_bytes()).map_err(|e| format!("cannot write sessions.json: {}", e))
}

/// Levels of a session tree: a session without a parent is level 1, a subsession of a subsession is level 3.
pub const MAX_LEVEL: usize = 3;

fn parent_id<'a>(all: &'a [Value], id: &str) -> Option<&'a str> {
    all.iter().find(|s| s["id"].as_str() == Some(id)).and_then(|s| s["parent"].as_str()).filter(|p| !p.is_empty())
}

/// The ancestors of `id`, nearest first. A loop in a damaged file ends the walk.
fn ancestors<'a>(all: &'a [Value], id: &str) -> Vec<&'a str> {
    let mut out: Vec<&'a str> = Vec::new();
    let mut at = parent_id(all, id);
    while let Some(p) = at {
        if p == id || out.contains(&p) {
            break;
        }
        out.push(p);
        at = parent_id(all, p);
    }
    out
}

/// The level of a session: 1 without a parent. A parent that is not stored yet counts as level 1.
fn level_in(all: &[Value], id: &str) -> usize {
    ancestors(all, id).len() + 1
}

/// How many levels hang below and including `id`.
fn height(all: &[Value], id: &str, seen: usize) -> usize {
    if seen > MAX_LEVEL {
        return seen;
    }
    1 + all.iter().filter(|s| s["parent"].as_str() == Some(id)).filter_map(|s| s["id"].as_str()).map(|c| height(all, c, seen + 1)).max().unwrap_or(0)
}

/// The level of a stored or not yet stored session.
pub fn level(ctx: &Ctx, id: &str) -> usize {
    level_in(&load(ctx), id)
}

/// Makes `child` a subsession of `parent`. Refused: itself, a loop, and a tree deeper than `MAX_LEVEL`. The parent may
/// still be unstored (its first turn runs); the child then shows alone until the parent is listed.
pub fn set_parent(ctx: &Ctx, child: &str, parent: &str, kind: &str) -> Result<(), String> {
    if child.is_empty() || parent.is_empty() || child == parent {
        return Err("NOT linked. A session cannot be its own subsession.".to_string());
    }
    let mut said = Err(format!("no session {}. penelope sessions lists them.", child));
    update(ctx, |all| {
        if ancestors(all, parent).contains(&child) {
            said = Err("NOT linked. That would make a loop of subsessions.".to_string());
            return false;
        }
        if level_in(all, parent) + height(all, child, 0) > MAX_LEVEL {
            said = Err(format!("NOT linked. Subsessions are {} levels deep at most.", MAX_LEVEL));
            return false;
        }
        match all.iter_mut().find(|s| s["id"].as_str() == Some(child)) {
            Some(entry) => {
                entry["parent"] = json!(parent);
                entry["child_kind"] = json!(kind);
                said = Ok(());
                true
            }
            None => false,
        }
    })?;
    said
}

/// `set_parent` for a link that must not get lost: where the tree would become too deep, the child hangs under the
/// nearest ancestor of `parent` that still has room.
pub fn attach(ctx: &Ctx, child: &str, parent: &str, kind: &str) -> Result<(), String> {
    let all = load(ctx);
    let mut chain = vec![parent];
    chain.extend(ancestors(&all, parent));
    let at = chain.iter().find(|p| level_in(&all, p) < MAX_LEVEL).copied().unwrap_or(parent);
    set_parent(ctx, child, at, kind)
}

/// Before an entry leaves the list for good, its children move up one level.
fn release_children(all: &mut [Value], gone: &Value) {
    let (id, up) = (gone["id"].as_str().unwrap_or("").to_string(), gone["parent"].clone());
    if id.is_empty() {
        return;
    }
    for s in all.iter_mut().filter(|s| s["parent"].as_str() == Some(id.as_str())) {
        if up.is_string() && up != s["id"] {
            s["parent"] = up.clone();
        } else if let Some(map) = s.as_object_mut() {
            map.remove("parent");
            map.remove("child_kind");
        }
    }
}

/// The setting in memory that says no person started this run: a test, an agent or a timer called `penelope ask`. Its
/// chat is stored and can be resumed by id, but the lists of the interfaces leave it out.
pub const BY_SCRIPT: &str = "_by_script";

/// Entries in the list. Above the first number the oldest chats of programs go, above the second those of the person.
const KEEP: (usize, usize) = (200, 1000);

/// Writes or updates the entry of one conversation. The title is the first request, cut to 70 characters. A
/// `sessions.json` that cannot be read stays as it is; the error comes back.
pub fn record(ctx: &Ctx, id: &str, request: &str, turns: u64, tokens: (u64, u64)) -> Result<(), String> {
    record_full(ctx, id, request, turns, tokens, 0.0, "")
}

/// `record` with the euro this turn cost (added to the total of the session) and the work mode of the chat.
pub fn record_full(ctx: &Ctx, id: &str, request: &str, turns: u64, tokens: (u64, u64), eur: f64, mode: &str) -> Result<(), String> {
    // Resolve branch before acquiring sessions.lock so git subprocess never stalls parallel callers.
    let branch = crate::git::current_branch(&crate::git::project_dir(ctx));
    let by_script = ctx.cfg[BY_SCRIPT] == true;
    let mut dropped: Vec<String> = Vec::new();
    update(ctx, |all| {
        let mut entry = match all.iter().position(|s| s["id"].as_str() == Some(id)) {
            Some(i) => all.remove(i),
            None => {
                let title: String = without_injected_blocks(request).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(70).collect();
                let dir = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
                json!({"id": id, "title": title, "dir": dir, "started": now(), "script": by_script})
            }
        };
        // A chat a program started belongs to the person once the person goes on with it.
        if !by_script || entry["script"] != true { entry.as_object_mut().map(|e| e.remove("script")); }
        crate::cursor::set_session_label(entry["title"].as_str().unwrap_or(""));
        entry["last"] = json!(now());
        entry["turns"] = json!(turns);
        entry["in"] = json!(tokens.0);
        entry["out"] = json!(tokens.1);
        if eur.is_finite() && eur > 0.0 {
            entry["eur"] = json!(entry["eur"].as_f64().unwrap_or(0.0) + eur);
        }
        if !mode.is_empty() {
            entry["mode"] = json!(mode);
        }
        if let Some(ref b) = branch {
            entry["branch"] = json!(b);
        }
        all.push(entry);                 // the list is ordered by the last turn, newest at the end
        while all.len() > KEEP.0 {          // the chats of programs go first, so test runs push no chat of the person out
            let script = all[..all.len() - 1].iter().position(|s| s["script"] == true);
            if script.is_none() && all.len() <= KEEP.1 { break; }
            let at = script.or_else(|| all.iter().position(|s| s["pinned"] != json!(true))).unwrap_or(0);          // a pinned one stays while any other can go
            let gone = all.remove(at);
            release_children(all, &gone);
            // The files of a chat of the person stay on the disk, those of a program go with the entry.
            if gone["script"] == true { dropped.extend(gone["id"].as_str().map(String::from)); }
        }
        true
    })?;
    for id in &dropped { drop_files(ctx, id); }
    Ok(())
}

/// Removes what a chat left on the disk beside its entry.
fn drop_files(ctx: &Ctx, id: &str) {
    let _ = fs::remove_file(transcript_path(ctx, id));
    let _ = fs::remove_file(history_path(ctx, id));
    clear_turn_note(ctx, id);
    crate::files::drop_session_undo(ctx, id);
    crate::gates::save_session(ctx, id, None);
    crate::sessindex::remove(ctx, id);
    crate::suggest::drop_session(ctx, id);
}

/// The context of the last turn and the cache reads of the whole session, so a resume shows them again. `cached` is
/// None for a session whose earlier turns did not store it.
pub fn set_usage(ctx: &Ctx, id: &str, context: u64, cached: Option<u64>) -> Result<(), String> {
    change(ctx, id, |entry| {
        if context > 0 {
            entry["context"] = json!(context);
        }
        match cached {
            Some(n) => entry["cached"] = json!(n),
            None => entry["cached_unknown"] = json!(true),
        }
    })
}

/// Adds what subagents, checkers and summaries of a turn cost. It is a part of `eur`, so a price per token of the chat can
/// leave it out.
pub fn add_helpers(ctx: &Ctx, id: &str, eur: f64) -> Result<(), String> {
    if !eur.is_finite() || eur <= 0.0 { return Ok(()); }
    change(ctx, id, |entry| entry["helpers_eur"] = json!(entry["helpers_eur"].as_f64().unwrap_or(0.0) + eur))
}

/// The limit `/limit` set for one conversation. 0 is "no limit here", None takes the entry back to the setting.
pub fn set_limit(ctx: &Ctx, id: &str, eur: Option<f64>) -> Result<(), String> {
    change(ctx, id, |entry| match eur {
        Some(v) => entry["limit_eur"] = json!(v),
        None => { if let Some(map) = entry.as_object_mut() { map.remove("limit_eur"); } }
    })
}

/// The model a conversation ran its last message on: `{provider, model, effort, route}`. It goes on with this one after a
/// restart, whatever the settings of the project say then.
pub fn set_model(ctx: &Ctx, id: &str, pick: &Value) -> Result<(), String> {
    if all(ctx).iter().any(|s| s["id"].as_str() == Some(id) && s["model"] == *pick) { return Ok(()); }
    change(ctx, id, |entry| entry["model"] = pick.clone())
}

/// A request without the leading `[KI-CORTEX LEITPLANKEN]` or `[GEPINNTER KONTEXT]` blocks the window puts in front:
/// each block ends at its first empty line. A text that is only blocks stays as it is.
pub fn without_injected_blocks(request: &str) -> &str {
    let mut rest = request.trim_start();
    while rest.starts_with("[KI-CORTEX") || rest.starts_with("[GEPINNTER KONTEXT]") {
        match rest.split_once("\n\n") {
            Some((_, after)) if !after.trim().is_empty() => rest = after.trim_start(),
            _ => break,
        }
    }
    rest
}

/// The conversations, newest first, one line each. Archived sessions are left out; `penelope sessions --all` shows them.
pub fn list(ctx: &Ctx) -> String {
    list_with(ctx, false)
}

/// `list`, with the archived sessions when `include_archived`. The number of a line is its place in the whole list, so
/// `chat --resume N` and the commands of `penelope sessions` find the same session whether or not archived ones show.
pub fn list_with(ctx: &Ctx, include_archived: bool) -> String {
    let all = match load_checked(ctx) {
        Ok(all) => all,
        Err(e) => return format!("{}\n", e),
    };
    if all.is_empty() {
        return "no sessions yet. A session is stored after its first answer.\n".to_string();
    }
    let mut out = String::new();
    let shown = |s: &Value| include_archived || s["archived"] != json!(true);
    let newest: Vec<&Value> = all.iter().rev().filter(|s| s["script"] != true).collect();
    if newest.is_empty() {
        return "no sessions yet. The runs of programs are stored and open by their id.\n".to_string();
    }
    let hidden = newest.iter().filter(|s| !shown(s)).count();
    for (i, level) in tree_order(&all, &newest, &shown) {
        let s = newest[i];
        let marks = format!("{}{}", if s["pinned"] == json!(true) { " [pinned]" } else { "" }, if s["archived"] == json!(true) { " [archived]" } else { "" });
        let branch = if level == 0 { String::new() } else { format!("{}└ ", "  ".repeat(level - 1)) };
        out.push_str(&format!("{:>3}  {} UTC  {:<7}  {:>3} turns  {:>8} tokens in  {}{}{}\n", i + 1, stamp(s["last"].as_u64().unwrap_or(0)),
                              state_of(s), s["turns"].as_u64().unwrap_or(0), s["in"].as_u64().unwrap_or(0), branch, s["title"].as_str().unwrap_or(""), marks));
    }
    out.push_str("\npenelope chat --resume N goes on with session N.\n");
    if hidden > 0 {
        out.push_str(&format!("{} archived session{} hidden; penelope sessions --all shows them.\n", hidden, if hidden == 1 { "" } else { "s" }));
    }
    out
}

/// The nearest ancestor of `id` for which `shown` holds, or "". An archived parent is skipped, so its children show
/// one level up and come back under it when it is restored.
fn shown_parent<'a>(all: &'a [Value], id: &str, shown: &dyn Fn(&Value) -> bool) -> &'a str {
    ancestors(all, id).into_iter().find(|p| all.iter().any(|s| s["id"].as_str() == Some(*p) && shown(s))).unwrap_or("")
}

/// `rows` as a tree: the index of each shown row with its level below its root (0), children right after their parent.
fn tree_order(all: &[Value], rows: &[&Value], shown: &dyn Fn(&Value) -> bool) -> Vec<(usize, usize)> {
    let parents: Vec<&str> = rows.iter().map(|s| if shown(s) { shown_parent(all, s["id"].as_str().unwrap_or(""), shown) } else { "" }).collect();
    let mut out = Vec::new();
    let mut stack: Vec<(usize, usize)> = (0..rows.len()).rev().filter(|&i| shown(rows[i]) && parents[i].is_empty()).map(|i| (i, 0)).collect();
    while let Some((i, level)) = stack.pop() {
        out.push((i, level));
        let id = rows[i]["id"].as_str().unwrap_or("");
        stack.extend((0..rows.len()).rev().filter(|&k| !id.is_empty() && parents[k] == id).map(|k| (k, level + 1)));
    }
    out
}

/// Rows of `list_json` in tree order: children right after their parent, each with its `level` below the root (0).
pub fn tree_rows(rows: &[Value]) -> Vec<Value> {
    let refs: Vec<&Value> = rows.iter().collect();
    let links: Vec<Value> = rows.iter().map(|r| json!({"id": r["id"], "parent": r["parent"]})).collect();
    tree_order(&links, &refs, &|_| true).into_iter().map(|(i, level)| {
        let mut row = rows[i].clone();
        row["level"] = json!(level);
        row
    }).collect()
}

/// Every stored conversation, oldest first by its start. The tabs of the interface keep this order.
pub fn all(ctx: &Ctx) -> Vec<Value> {
    let mut all = load(ctx);
    all.sort_by_key(|s| s["started"].as_u64().unwrap_or(0));
    all
}

fn transcript_path(ctx: &Ctx, id: &str) -> std::path::PathBuf {
    let name: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    ctx.root.join("sessions").join(format!("{}.json", name))
}

/// What the interface showed in a conversation, so that a tab can show it again.
pub fn save_transcript(ctx: &Ctx, id: &str, items: &[Value]) {
    let sessions_dir = ctx.root.join("sessions");
    let _ = fs::create_dir_all(&sessions_dir);
    if let Ok(text) = serde_json::to_string(items) {
        let _ = crate::fslock::write_atomic(&transcript_path(ctx, id), text.as_bytes());
    }
    // The search index follows the transcript: the words of this session are replaced after each recorded turn.
    crate::sessindex::update(ctx, id, items);
}

pub fn load_transcript(ctx: &Ctx, id: &str) -> Vec<Value> {
    fs::read_to_string(transcript_path(ctx, id)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// An id for a conversation through an HTTP endpoint. The claude command names its own sessions.
pub fn new_id() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("api-{:x}-{}", nanos, std::process::id())
}

fn history_path(ctx: &Ctx, id: &str) -> std::path::PathBuf {
    let name: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    ctx.root.join("sessions").join(format!("{}.history.json", name))
}

/// Writes the messages of a conversation through an HTTP endpoint, in the wire format of its kind. The file holds
/// requests after the privacy filter, tool results after the privacy filter, and the blocks of the model as they came.
pub fn save_history(ctx: &Ctx, id: &str, kind: &str, model: &str, messages: &[Value]) {
    let _ = fs::create_dir_all(ctx.root.join("sessions"));
    let text = json!({"kind": kind, "model": model, "messages": messages}).to_string();
    let _ = crate::fslock::write_atomic(&history_path(ctx, id), text.as_bytes());
}

/// The model of the stored messages. The list is read often and the file can hold a megabyte, so each file is read once.
fn history_model(ctx: &Ctx, id: &str) -> Option<String> {
    static KNOWN: std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, Option<String>>> = std::sync::Mutex::new(std::collections::BTreeMap::new());
    let path = history_path(ctx, id);
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    known.entry(path).or_insert_with_key(|p| serde_json::from_str::<Value>(&fs::read_to_string(p).ok()?).ok()?["model"].as_str().map(str::to_string)).clone()
}

/// The stored messages of a conversation and their wire format. None for a session of the claude command.
pub fn load_history(ctx: &Ctx, id: &str) -> Option<(String, Vec<Value>)> {
    let v: Value = serde_json::from_str(&fs::read_to_string(history_path(ctx, id)).ok()?).ok()?;
    Some((v["kind"].as_str()?.to_string(), v["messages"].as_array()?.clone()))
}

/// Deletes one conversation: its entry, its transcript, its HTTP history, its undo records (the checkpoints of its
/// file changes; the files stay as they are) and its taint file. Returns false when the id is no stored session.
pub fn delete(ctx: &Ctx, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let mut found = false;
    let done = update(ctx, |all| {
        while let Some(at) = all.iter().position(|s| s["id"].as_str() == Some(id)) {
            let gone = all.remove(at);
            release_children(all, &gone);
            found = true;
        }
        found
    });
    if found && done.is_ok() {
        drop_files(ctx, id);
    }
    found && done.is_ok()
}

/// Stores a whole entry, in place of the one with its id (`carry.rs` reads chats of another computer in). The list is
/// ordered by the last turn.
pub(crate) fn put(ctx: &Ctx, entry: Value) -> Result<(), String> {
    update(ctx, |all| {
        all.retain(|s| s["id"] != entry["id"]);
        let last = entry["last"].as_u64().unwrap_or(0);
        let at = all.iter().rposition(|s| s["last"].as_u64().unwrap_or(0) <= last).map(|i| i + 1).unwrap_or(0);
        all.insert(at, entry);
        true
    })
}

/// Changes the entry of one stored session. An id that is not stored is an error.
pub(crate) fn change(ctx: &Ctx, id: &str, f: impl FnOnce(&mut Value)) -> Result<(), String> {
    let mut found = false;
    update(ctx, |all| match all.iter_mut().find(|s| s["id"].as_str() == Some(id)) {
        Some(entry) => {
            f(entry);
            found = true;
            true
        }
        None => false,
    })?;
    if found { Ok(()) } else { Err(format!("no session {}. penelope sessions lists them.", id)) }
}

/// The states of a session as the interfaces show them: a turn runs, the last turn ended, the person stopped it, it
/// failed. `stopped` also stands for a turn whose process is gone (the window closed, the process was killed).
pub const STATES: [&str; 4] = ["running", "done", "stopped", "failed"];

/// Stores the state of one session with this process as its owner. A session that is not stored yet (its first turn
/// still runs) is left alone; nothing fails because of a state.
pub fn set_state(ctx: &Ctx, id: &str, state: &str) {
    if id.is_empty() || !STATES.contains(&state) {
        return;
    }
    let _ = change(ctx, id, |s| {
        s["state"] = json!(state);
        stamp_state(s);
    });
}

fn stamp_state(s: &mut Value) {
    s["state_pid"] = json!(std::process::id());
    s["state_start"] = json!(crate::ask::pid_start(std::process::id()));
    s["state_at"] = json!(now());
}

/// Whether the process that wrote the state of this entry still runs. The start time tells it from a later process with
/// the same id.
fn state_owner_runs(entry: &Value) -> bool {
    let pid = entry["state_pid"].as_u64().unwrap_or(0);
    crate::platform::process_alive(pid, "penelope")
        && u32::try_from(pid).is_ok_and(|p| crate::ask::same_process(p, entry["state_start"].as_u64()))
}

/// The process that answers in this conversation right now, when it is another one than this.
pub fn answers_elsewhere(ctx: &Ctx, id: &str) -> Option<u64> {
    let all = all(ctx);
    let s = all.iter().find(|s| !id.is_empty() && s["id"].as_str() == Some(id))?;
    let pid = s["state_pid"].as_u64().unwrap_or(0);
    (s["state"] == "running" && pid != u64::from(std::process::id()) && state_owner_runs(s)).then_some(pid)
}

/// The refusal of a second program in one conversation.
pub fn elsewhere_text(pid: u64) -> String {
    format!("this chat is answering in another window or terminal right now (process {}). Wait until it is done, or start a new chat.", pid)
}

/// Marks a conversation as answering in this process and returns its entry as it was before. Two programs that answer in
/// one conversation at the same time would each store their own messages over those of the other, so the second one gets
/// the process id of the first as an error.
pub fn begin_turn(ctx: &Ctx, id: &str) -> Result<Option<Value>, u64> {
    let (mut before, mut other) = (None, None);
    let _ = update(ctx, |all| {
        let Some(s) = all.iter_mut().find(|s| !id.is_empty() && s["id"].as_str() == Some(id)) else { return false };
        let pid = s["state_pid"].as_u64().unwrap_or(0);
        if s["state"] == "running" && pid != u64::from(std::process::id()) && state_owner_runs(s) {
            other = Some(pid);
            return false;
        }
        before = Some(s.clone());
        s["state"] = json!("running");
        stamp_state(s);
        true
    });
    match other { Some(pid) => Err(pid), None => Ok(before) }
}

fn turn_note_path(ctx: &Ctx, id: &str) -> Option<std::path::PathBuf> {
    let plain = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    plain.then(|| ctx.root.join("sessions").join(format!("{}.turn.json", id)))
}

/// What the running turn used so far. A turn is booked at its end, so a window closed in the middle of a long one lost its
/// cost, its tokens and the size of its context. `note` holds the model, the tokens and the cost of its helpers.
pub fn note_turn(ctx: &Ctx, id: &str, mut note: Value) {
    let Some(path) = turn_note_path(ctx, id) else { return };
    note["pid"] = json!(std::process::id());
    let _ = fs::create_dir_all(ctx.root.join("sessions"));
    let _ = crate::fslock::write_atomic(&path, note.to_string().as_bytes());
}

/// The turn ended here and is booked the normal way.
pub fn clear_turn_note(ctx: &Ctx, id: &str) {
    if let Some(path) = turn_note_path(ctx, id) { let _ = fs::remove_file(path); }
}

/// Books the turns whose process ended before them: into the day of `usage.json` and into their conversations. Returns
/// how many. A project is looked through once per process.
pub fn book_lost_turns(ctx: &Ctx) -> usize {
    static SEEN: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.contains(&ctx.root) { return 0; }
    seen.push(ctx.root.clone());
    book_lost_turns_now(ctx)
}

/// Ends the message history of a turn that was cut off with the program, so the next request is a valid one and the model
/// knows what happened. False when the turn left no messages: then the context is the one of the turn before.
fn close_cut_turn(ctx: &Ctx, id: &str) -> bool {
    let Some((kind, mut messages)) = load_history(ctx, id) else { return false };
    let Some(start) = messages.iter().rposition(crate::compact::starts_turn) else { return false };
    if messages.last().is_none_or(|m| m["role"] == "assistant") { return false; }
    let mut turn = messages.split_off(start);
    let Some(kept) = crate::backend::stopped_turn(&mut turn, &kind, "The program ended") else { return false };
    messages.extend(kept);
    let model = fs::read_to_string(history_path(ctx, id)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["model"].as_str().map(str::to_string)).unwrap_or_default();
    save_history(ctx, id, &kind, &model, &messages);
    true
}

pub(crate) fn book_lost_turns_now(ctx: &Ctx) -> usize {
    fs::read_dir(ctx.root.join("sessions")).into_iter().flatten().flatten()
        .filter_map(|f| f.file_name().to_string_lossy().strip_suffix(".turn.json").map(str::to_string))
        .filter(|id| book_lost_turn(ctx, id).is_some()).count()
}

/// Books the turn of one conversation that ended with its process: its new input, cache reads and output. None when there
/// is nothing to book. The command line has no look over all conversations, so a chat does this when it goes on.
pub fn book_lost_turn(ctx: &Ctx, id: &str) -> Option<[u64; 3]> {
    let path = turn_note_path(ctx, id)?;
    let note: Value = serde_json::from_str(&fs::read_to_string(&path).ok()?).unwrap_or(Value::Null);
    let pid = note["pid"].as_u64().unwrap_or(0);
    if pid == u64::from(std::process::id()) || crate::platform::process_alive(pid, "penelope") { return None; }
    // The one that takes the file books it: two windows may start at the same time.
    let mine = path.with_extension(format!("{}.booked", std::process::id()));
    fs::rename(&path, &mine).ok()?;
    let _ = fs::remove_file(&mine);
    let n = |k: &str| note[k].as_u64().unwrap_or(0);
    let model = note["model"].as_str().unwrap_or("");
    if n("in") + n("cached") + n("out") == 0 || model.is_empty() { return None; }
    let before = crate::cost::total_eur(ctx);
    if note["claude"] == true {
        crate::cost::record_cached(ctx, "lead", model, n("in"), n("out"), 0, n("cached"));
    } else {
        // As `Usage::billed_in` books a turn that ended: a cache read counts with its share of the input price.
        let read = n("cached") / if note["half"] == true { 2 } else { 10 };
        crate::cost::record_cached(ctx, "lead", model, n("in") + read, n("out"), n("cached"), 0);
    }
    let helpers = note["helpers_eur"].as_f64().unwrap_or(0.0).max(0.0);
    let eur = (crate::cost::total_eur(ctx) - before).max(0.0) + helpers;
    let context = note["claude"] == true || close_cut_turn(ctx, id);
    let _ = change(ctx, id, |s| {
        for (key, more) in [("in", n("in")), ("out", n("out"))] { s[key] = json!(s[key].as_u64().unwrap_or(0) + more); }
        if s["cached_unknown"] != true { s["cached"] = json!(s["cached"].as_u64().unwrap_or(0) + n("cached")); }
        if context && n("context") > 0 { s["context"] = json!(n("context")); }
        if eur > 0.0 { s["eur"] = json!(s["eur"].as_f64().unwrap_or(0.0) + eur); }
        if helpers > 0.0 { s["helpers_eur"] = json!(s["helpers_eur"].as_f64().unwrap_or(0.0) + helpers); }
        if s["state"] == "running" { s["state"] = json!("stopped"); }
    });
    Some([n("in"), n("cached"), n("out")])
}

/// The state to show: a `running` turn whose process no longer lives counts as `stopped`. An entry from before the
/// states existed counts as `done`.
pub fn state_of(entry: &Value) -> &'static str {
    let state = STATES.iter().find(|s| entry["state"].as_str() == Some(**s)).copied().unwrap_or("done");
    if state == "running" {
        let pid = entry["state_pid"].as_u64().unwrap_or(0);
        if pid != u64::from(std::process::id()) && !state_owner_runs(entry) {
            return "stopped";
        }
    }
    state
}

/// Gives a session a new name, at most 120 characters on one line. An empty name is refused.
pub fn rename(ctx: &Ctx, id: &str, title: &str) -> Result<(), String> {
    let title: String = title.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect();
    if title.is_empty() {
        return Err("NOT renamed. The name is empty.".to_string());
    }
    change(ctx, id, |e| e["title"] = json!(title))
}

/// Archives a session (`on`) or brings it back. An archived session stays on disk and out of `list_json`.
pub fn archive(ctx: &Ctx, id: &str, on: bool) -> Result<(), String> {
    change(ctx, id, |e| e["archived"] = json!(on))
}

/// Pins a session (`on`) or unpins it. A pinned session is the last one a full list drops.
pub fn pin(ctx: &Ctx, id: &str, on: bool) -> Result<(), String> {
    change(ctx, id, |e| e["pinned"] = json!(on))
}

/// A copy of a stored session under a new id, titled `OLD (fork)`: the entry, the transcript, the history and the taint
/// of an endpoint session (a fork of a tainted session stays tainted). A session of the claude command keeps its
/// messages in the claude command, which Penelope cannot copy: its fork would be a blank chat with an orphan entry, so
/// it is refused. Returns the new id.
pub fn fork(ctx: &Ctx, id: &str) -> Result<String, String> {
    if !load(ctx).iter().any(|s| s["id"].as_str() == Some(id)) {
        return Err(format!("no session {}. penelope sessions lists them.", id));
    }
    // A session of the claude command keeps its messages in the claude command. Its fork goes on from the transcript:
    // the requests and answers become the history, and the next turn carries them as text into a new claude session.
    let rebuilt = match load_history(ctx, id) {
        Some(_) => None,
        None => {
            let h = history_from_transcript(&load_transcript(ctx, id));
            if h.is_empty() {
                return Err("NOT forked. This session runs in the claude command and its transcript holds no answered request to go on from. Start a new session.".to_string());
            }
            Some(h)
        }
    };
    let new = new_id();
    let mut created = false;
    update(ctx, |all| {
        let Some(old) = all.iter().find(|s| s["id"].as_str() == Some(id)).cloned() else { return false };
        let mut entry = old.clone();
        let title = old["title"].as_str().unwrap_or("").trim().to_string();
        entry["id"] = json!(new);
        entry["title"] = json!(format!("{} (fork)", title).chars().take(130).collect::<String>());
        entry["started"] = json!(now());
        entry["last"] = json!(now());
        entry["fork_of"] = json!(id);
        entry["archived"] = json!(false);
        entry["pinned"] = json!(false);
        entry["eur"] = json!(0.0);
        entry["helpers_eur"] = json!(0.0);
        if rebuilt.is_some() {
            entry["from_transcript"] = json!(true);
        }
        all.push(entry);
        created = true;
        true
    })?;
    if !created {
        return Err(format!("no session {}. penelope sessions lists them.", id));
    }
    let _ = fs::create_dir_all(ctx.root.join("sessions"));
    let _ = fs::copy(transcript_path(ctx, id), transcript_path(ctx, &new));
    match &rebuilt {
        Some(h) => save_history(ctx, &new, "openai", "", h),
        None => { let _ = fs::copy(history_path(ctx, id), history_path(ctx, &new)); }
    }
    crate::gates::copy_session(ctx, id, &new);
    Ok(new)
}

/// A fork that keeps the session only up to its `n`-th message of the person (0 is the first): the copy is cut there
/// (see `cut_before`), the original stays as it was. A cut that fails removes the copy again.
pub fn fork_at(ctx: &Ctx, id: &str, n: usize) -> Result<String, String> {
    let new = fork(ctx, id)?;
    if let Err(e) = cut_before(ctx, &new, n) {
        delete(ctx, &new);
        return Err(e.replacen("NOT cut.", "NOT forked.", 1));
    }
    Ok(new)
}

/// The history a session of the claude command goes on from after a fork or a cut: the requests and answers of its
/// transcript as chat-completions messages, tool cards as one line. Transcript items come as `{k, t}` (the window) or
/// as `{role, text}` (the terminal).
pub(crate) fn history_from_transcript(items: &[Value]) -> Vec<Value> {
    let kt: Vec<Value> = items.iter().map(|i| {
        if i["k"].is_string() {
            return i.clone();
        }
        let k = if is_user_item(i) { "user" } else if is_answer_item(i) { "reply" } else { "" };
        json!({"k": k, "t": i[text_field(i)].as_str().unwrap_or("")})
    }).collect();
    crate::histconv::from_transcript(&kt)
}

/// The messages a chat goes on from when only its transcript is left. A turn that ended before an answer stays in, as
/// the request and a note about its work (see `unfinished_turn`): dropping it made a stopped chat start from nothing.
/// A request that did no work and ended with an error of its own stays out: a policy refused it, or it would fail every
/// later turn as well. Empty when the transcript holds no request.
fn history_from_turns(items: &[Value]) -> Vec<Value> {
    let starts: Vec<usize> = items.iter().enumerate().filter(|(_, i)| is_user_item(i)).map(|(k, _)| k).collect();
    let turn = |k: usize| &items[starts[k]..starts.get(k + 1).copied().unwrap_or(items.len())];
    // A message sent into a running turn is an item of the person too, so a turn without an answer counts as ended only
    // with an error, at the end of the chat, or in front of such a turn.
    let mut ended = vec![false; starts.len()];
    for k in (0..starts.len()).rev() {
        ended[k] = !turn(k).iter().any(is_answer_item)
            && (k + 1 == starts.len() || ended[k + 1] || turn(k).iter().any(|i| i["k"] == "error"));
    }
    let mut out = Vec::new();
    let mut k = 0;
    while k < starts.len() {
        if ended[k] {
            let work = turn(k).iter().any(|i| i["k"] == "tool" || i["k"] == "text");
            let refused = turn(k).iter().rev().find(|i| i["k"] == "error").is_some_and(|i| !crate::backend::request_is_sound(i["t"].as_str().unwrap_or("")));
            if work || !refused { out.extend(unfinished_turn(turn(k))); }
            k += 1;
            continue;
        }
        let from = starts[k];
        while k < starts.len() && !ended[k] { k += 1; }
        out.extend(history_from_transcript(&items[from..starts.get(k).copied().unwrap_or(items.len())]));
    }
    out
}

/// How the note of `unfinished_turn` begins.
pub(crate) const ENDED_EARLY: &str = "(This turn ended before an answer.";

/// A turn that ended before its answer, as two messages: the request, then what the agent said on the way, the calls
/// that ran with their targets, the plan and why it ended. The results of the calls are left out, they may hold text
/// from outside.
pub(crate) fn unfinished_turn(items: &[Value]) -> [Value; 2] {
    let cut = |v: &Value, n: usize| v.as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ").chars().take(n).collect::<String>();
    let request = json!({"role": "user", "content": items[0][text_field(&items[0])].as_str().unwrap_or("")});
    let calls: Vec<String> = items.iter().filter(|i| i["k"] == "tool")
        .map(|i| format!("- {} {}{}", cut(&i["name"], 40), cut(&i["detail"], 140), if i["state"] == "failed" { " (failed)" } else { "" })).collect();
    let words: Vec<String> = items.iter().filter(|i| i["k"] == "text").map(|i| cut(&i["t"], 400)).filter(|w| !w.is_empty()).map(|w| format!("- {}", w)).collect();
    let mut said = ENDED_EARLY.to_string();
    if let Some(e) = items.iter().rev().find(|i| i["k"] == "error") { said.push_str(&format!(" {}", cut(&e["t"], 200).split(". Raise it").next().unwrap_or(""))); }          // how to raise a limit is for the person
    if !calls.is_empty() {
        let from = calls.len().saturating_sub(120);
        said.push_str(&format!(" {} calls ran and their changes stay. Their results are not here any more: read a file again before you change it.", calls.len()));
        if from > 0 { said.push_str(&format!(" The last {}:", calls.len() - from)); }
        said.push_str(&format!("\n{}", calls[from..].join("\n")));
    }
    if !words.is_empty() {
        said.push_str(&format!("\nYour words during the turn:\n{}", words[words.len().saturating_sub(20)..].join("\n")));
    }
    if let Some(plan) = items.iter().rev().find(|i| i["k"] == "plan").and_then(|p| p["items"].as_array()) {
        let steps: Vec<String> = plan.iter().map(|s| format!("- [{}] {}", cut(&s["state"], 20), cut(&s["text"], 200))).collect();
        said.push_str(&format!("\nThe plan:\n{}", steps.join("\n")));
    }
    said.push(')');
    [request, json!({"role": "assistant", "content": said})]
}

/// The messages of a chat through an endpoint whose history was never stored, because its turn failed before the first
/// answer. Empty when the transcript holds no request.
pub(crate) fn history_from_failed_turn(ctx: &Ctx, id: &str) -> Vec<Value> {
    history_from_turns(&load_transcript(ctx, id))
}

/// The messages before the request that is about to run. A front end stores that request first, so a request at the very
/// end of the transcript is left out.
pub(crate) fn history_before_request(ctx: &Ctx, id: &str) -> Vec<Value> {
    let mut items = load_transcript(ctx, id);
    if items.last().is_some_and(is_user_item) { items.pop(); }
    history_from_turns(&items)
}

/// True for an item of the transcript that holds an answer of the agent.
fn is_answer_item(i: &Value) -> bool {
    i["k"].as_str() == Some("reply") || i["role"].as_str() == Some("assistant") || i["type"].as_str() == Some("assistant")
}

/// Cuts a session before its `n`-th message of the person (0 is the first): that message and everything after it
/// leave the transcript, and the history loses their turns (a request that failed may be missing there). When the history holds fewer turns than that, because a summary replaced older turns, it is
/// built again from the kept transcript. A session of the claude command has no history Penelope can cut; it gets one
/// from the kept transcript and is marked `from_transcript`, so its next turn carries that text into a new claude
/// session. A front end may then drop the old entry. A claude session with no answered turn left is refused: there is
/// nothing to go on from. Returns how many messages of the person were dropped.
pub fn cut_before(ctx: &Ctx, id: &str, n: usize) -> Result<usize, String> {
    if !load(ctx).iter().any(|s| s["id"].as_str() == Some(id)) {
        return Err(format!("no session {}. penelope sessions lists them.", id));
    }
    let mut items = load_transcript(ctx, id);
    let users: Vec<usize> = items.iter().enumerate().filter(|(_, i)| is_user_item(i)).map(|(k, _)| k).collect();
    let Some(&at) = users.get(n) else {
        return Err(format!("NOT cut. Session {} holds {} messages of the person; there is none at position {}.", id, users.len(), n + 1));
    };
    // A request counts as a turn of the history when an answer follows it before the next request.
    let answered = |k: usize| {
        let end = users.iter().find(|&&u| u > users[k]).copied().unwrap_or(items.len());
        items[users[k] + 1..end].iter().any(is_answer_item)
    };
    let answered_turns = (n..users.len()).filter(|&k| answered(k)).count();
    let dropped = users.len() - n;
    let was_answered: Vec<bool> = (0..users.len()).map(answered).collect();
    let shown_requests: Vec<String> = users.iter().map(|&u| items[u][text_field(&items[u])].as_str().unwrap_or("").to_string()).collect();
    items.truncate(at);
    // A history built from a transcript before (a cut or forked claude session) is built again from the kept part.
    let from_transcript = load(ctx).iter().any(|s| s["id"].as_str() == Some(id) && s["from_transcript"].as_bool() == Some(true));
    match load_history(ctx, id).filter(|_| !from_transcript) {
        Some((kind, mut messages)) => {
            let starts: Vec<usize> = messages.iter().enumerate().filter(|(_, m)| crate::compact::starts_turn(m)).map(|(k, _)| k).collect();
            let model = fs::read_to_string(history_path(ctx, id)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v["model"].as_str().map(str::to_string)).unwrap_or_default();
            // A turn that was stopped or failed has no answer in the transcript, but the history may hold it.
            let mut dropped_turns = 0;
            for k in (n..users.len()).rev() {
                let shown = shown_requests[k].trim();
                let same = || starts.len().checked_sub(dropped_turns + 1).is_some_and(|at| {
                    let said = history_text(&messages[starts[at]]);
                    !shown.is_empty() && (said.trim() == shown || said.trim().ends_with(&format!("\n{}", shown)))
                });
                if was_answered[k] || same() { dropped_turns += 1; }
            }
            if dropped_turns > 0 && starts.len() >= dropped_turns {
                messages.truncate(starts[starts.len() - dropped_turns]);
                save_history(ctx, id, &kind, &model, &messages);
            } else if dropped_turns > 0 {
                save_history(ctx, id, "openai", &model, &history_from_transcript(&items));
            }
        }
        None => {
            let h = history_from_transcript(&items);
            if h.is_empty() {
                return Err("NOT cut. This session runs in the claude command, and no answered request would stay to go on from. Start a new session.".to_string());
            }
            save_history(ctx, id, "openai", "", &h);
            change(ctx, id, |e| e["from_transcript"] = json!(true))?;
        }
    }
    save_transcript(ctx, id, &items);
    change(ctx, id, |e| e["turns"] = json!(e["turns"].as_u64().unwrap_or(0).saturating_sub(answered_turns as u64)))?;
    Ok(dropped)
}

/// The text of a message of a stored history, in any wire format.
fn history_text(m: &Value) -> String {
    match &m["content"] {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// True for an item of the transcript that the person wrote. The interfaces store it as `role`, `type` or `k`.
fn is_user_item(i: &Value) -> bool {
    i["role"].as_str() == Some("user") || i["type"].as_str() == Some("user") || i["k"].as_str() == Some("user")
}

/// The field of a transcript item that holds its text.
fn text_field(i: &Value) -> &'static str {
    if i.get("text").is_some() { "text" } else if i.get("content").is_some() { "content" } else if i.get("t").is_some() { "t" } else { "text" }
}

/// Prepares the edit of the last message of the person. The transcript is cut after that message and shows the new
/// text. The history of an endpoint session is cut before the message, because the next turn adds the new text itself,
/// but only when its last message of the person is that message: after a failed turn the history lacks it (a failed
/// turn leaves no half exchange), and the cut would remove the turn before. The turn count falls by one when the history
/// was cut. A session of the claude command has no history Penelope can cut and is refused: fork it, or start a new
/// session.
pub fn edit_last_user(ctx: &Ctx, id: &str, new_text: &str) -> Result<(), String> {
    let new_text = new_text.trim();
    if new_text.is_empty() {
        return Err("NOT edited. The new text is empty.".to_string());
    }
    if !load(ctx).iter().any(|s| s["id"].as_str() == Some(id)) {
        return Err(format!("no session {}. penelope sessions lists them.", id));
    }
    let mut items = load_transcript(ctx, id);
    let last_item = items.iter().rposition(is_user_item);
    let Some((kind, mut messages)) = load_history(ctx, id) else {
        let Some(last) = last_item else {
            return Err("NOT edited. This session has no transcript messages to edit. Start a new session.".to_string());
        };
        let prior_items = items[..last].to_vec();
        let rebuilt = history_from_transcript(&prior_items);
        save_history(ctx, id, "openai", "", &rebuilt);
        items.truncate(last + 1);
        let field = text_field(&items[last]);
        items[last][field] = json!(new_text);
        save_transcript(ctx, id, &items);
        change(ctx, id, |e| {
            e["from_transcript"] = json!(true);
            e["turns"] = json!(e["turns"].as_u64().unwrap_or(0).saturating_sub(1));
        })?;
        return Ok(());
    };
    let last_history = messages.iter().rposition(crate::compact::starts_turn);
    if last_item.is_none() && last_history.is_none() {
        return Err("NOT edited. The session holds no message of the person.".to_string());
    }
    // The history message may carry a block of messages from other sessions in front of the text of the person.
    let same = match (last_history, last_item) {
        (Some(h), Some(i)) => {
            let (said, shown) = (history_text(&messages[h]), items[i][text_field(&items[i])].as_str().unwrap_or("").trim().to_string());
            let said = said.trim();
            !shown.is_empty() && (said == shown || said.ends_with(&format!("\n{}", shown)))
        }
        _ => false,
    };
    if same {
        messages.truncate(last_history.unwrap_or(0));
        let model = fs::read_to_string(history_path(ctx, id)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v["model"].as_str().map(str::to_string)).unwrap_or_default();
        save_history(ctx, id, &kind, &model, &messages);
    }
    if let Some(last) = last_item {
        items.truncate(last + 1);
        let field = text_field(&items[last]);
        items[last][field] = json!(new_text);
        save_transcript(ctx, id, &items);
    }
    if same {
        change(ctx, id, |e| e["turns"] = json!(e["turns"].as_u64().unwrap_or(1).saturating_sub(1)))?;
    }
    Ok(())
}

/// The sessions for a front end: `{"sessions": [{id, title, created, updated, turns, cost_eur, archived, pinned,
/// mode}], "archived": n}`. Pinned first, then the newest by `updated`. Archived sessions are listed only with
/// `include_archived`; `archived` counts them either way.
pub fn list_json(ctx: &Ctx, include_archived: bool) -> Value {
    let all = load(ctx);
    let archived = all.iter().filter(|s| s["archived"] == json!(true) && s["script"] != json!(true)).count();
    let shown = |s: &Value| s["script"] != json!(true) && (include_archived || s["archived"] != json!(true));
    let mut rows: Vec<Value> = all.iter().filter(|s| shown(s)).map(|s| json!({
        "parent": shown_parent(&all, s["id"].as_str().unwrap_or(""), &shown), "child_kind": s["child_kind"].as_str().unwrap_or(""),
        "id": s["id"].as_str().unwrap_or(""), "title": s["title"].as_str().unwrap_or(""),
        "created": s["started"].as_u64().unwrap_or(0), "updated": s["last"].as_u64().unwrap_or(0),
        "turns": s["turns"].as_u64().unwrap_or(0), "cost_eur": s["eur"].as_f64().unwrap_or(0.0),
        "archived": s["archived"].as_bool().unwrap_or(false), "pinned": s["pinned"].as_bool().unwrap_or(false),
        "mode": s["mode"].as_str().unwrap_or(""), "branch": s["branch"].as_str().unwrap_or(""), "state": state_of(s),
    })).collect();
    rows.sort_by(|a, b| b["pinned"].as_bool().cmp(&a["pinned"].as_bool()).then(b["updated"].as_u64().cmp(&a["updated"].as_u64())));
    json!({"sessions": rows, "archived": archived})
}

/// `penelope sessions [list|--all|rename ID TITLE|archive ID|unarchive ID|pin ID|unpin ID|fork ID|delete ID --yes]`.
/// ID is the full id, the start of an id that no other session shares, or `#N` for line N of the list. A bare number
/// is the start of an id, not a line: a command that deletes must not take a line that moved since the list was read.
pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let verb = args.first().map(String::as_str).unwrap_or("list");
    let id_of = || -> Result<String, String> {
        let key = args.get(1).cloned().unwrap_or_default();
        if key.is_empty() || key.starts_with("--") {
            return Err(format!("usage: penelope sessions {} ID", verb));
        }
        resolve(ctx, &key).map(|e| e["id"].as_str().unwrap_or("").to_string())
    };
    match verb {
        "list" => Ok(list(ctx)),
        "--all" | "all" => Ok(list_with(ctx, true)),
        "rename" => {
            let id = id_of()?;
            rename(ctx, &id, &args[2..].join(" "))?;
            Ok(format!("session {} renamed\n", id))
        }
        "archive" | "unarchive" => {
            let id = id_of()?;
            archive(ctx, &id, verb == "archive")?;
            Ok(format!("session {} {}\n", id, if verb == "archive" { "archived" } else { "back in the list" }))
        }
        "pin" | "unpin" => {
            let id = id_of()?;
            pin(ctx, &id, verb == "pin")?;
            Ok(format!("session {} {}\n", id, if verb == "pin" { "pinned" } else { "unpinned" }))
        }
        "fork" => {
            let id = id_of()?;
            // --at N keeps the session up to its N-th request (1 is the first): the copy ends before that request.
            match args.iter().position(|a| a == "--at").and_then(|k| args.get(k + 1)) {
                Some(n) => {
                    let n: usize = n.parse().ok().filter(|n| *n >= 1).ok_or("NOT forked. --at takes the number of a request, 1 is the first.")?;
                    Ok(format!("session {} forked as {} before request {}\n", id, fork_at(ctx, &id, n - 1)?, n))
                }
                None => Ok(format!("session {} forked as {}\n", id, fork(ctx, &id)?)),
            }
        }
        "cut" => {
            let id = id_of()?;
            let n: usize = args.get(2).and_then(|n| n.parse().ok()).filter(|n| *n >= 1).ok_or("NOT cut. sessions cut ID N drops request N (1 is the first) and everything after it.")?;
            if !args.iter().any(|a| a == "--yes") {
                return Err(format!("NOT cut. This drops request {} of session {} and everything after it from the transcript and the history. Add --yes.", n, id));
            }
            let dropped = cut_before(ctx, &id, n - 1)?;
            Ok(format!("session {} cut before request {}: {} requests dropped\n", id, n, dropped))
        }
        "delete" => {
            let id = id_of()?;
            if !args.iter().any(|a| a == "--yes") {
                return Err(format!("NOT deleted. This removes session {} with its transcript, history and checkpoints for good. Add --yes.", id));
            }
            if delete(ctx, &id) { Ok(format!("session {} deleted\n", id)) } else { Err(format!("no session {}", id)) }
        }
        "export" | "import" => crate::carry::cli(ctx, args),
        "search" => {
            let query = args[1..].join(" ");
            if query.trim().is_empty() { return Err("usage: penelope sessions search WORDS".to_string()); }
            Ok(crate::sessindex::text(ctx, &query, 10))
        }
        other => Err(format!("unknown sessions command {}. The commands are list, --all, search, rename, archive, unarchive, pin, unpin, fork, cut, delete, export and import.", other)),
    }
}

/// Session `n` of the list, 1 is the newest. The runs of programs have no number.
fn numbered(all: &[Value], n: usize) -> Option<Value> {
    all.iter().rev().filter(|s| s["script"] != true).nth(n.checked_sub(1)?).cloned()
}

/// The one session that `key` names: a full id, `#N` (line N of the list, 1 is the newest), or the start of an id that
/// only one session has. Several sessions with that start are an error that lists them; there is no newest-wins.
pub fn resolve(ctx: &Ctx, key: &str) -> Result<Value, String> {
    let all = load(ctx);
    let key = key.trim();
    if let Some(n) = key.strip_prefix('#') {
        let n: usize = n.parse().map_err(|_| format!("no session {}. #N takes a line number of penelope sessions.", key))?;
        return numbered(&all, n).ok_or_else(|| format!("no session {} in the list (penelope sessions)", key));
    }
    if key.is_empty() {
        return Err("no session named. penelope sessions lists them.".to_string());
    }
    if let Some(s) = all.iter().find(|s| s["id"].as_str() == Some(key)) {
        return Ok(s.clone());
    }
    let hits: Vec<&Value> = all.iter().rev().filter(|s| s["id"].as_str().map(|id| id.starts_with(key)).unwrap_or(false)).collect();
    match hits.len() {
        0 => Err(format!("no session {} in the list (penelope sessions)", key)),
        1 => Ok(hits[0].clone()),
        n => {
            let shown: Vec<String> = hits.iter().take(5).map(|s| format!("{} ({})", s["id"].as_str().unwrap_or(""), s["title"].as_str().unwrap_or("").chars().take(30).collect::<String>())).collect();
            Err(format!("{} sessions start with {}: {}{}. Use more of the id, or #N for a line of the list.", n, key, shown.join(", "), if n > 5 { ", ..." } else { "" }))
        }
    }
}

/// A conversation by its number in the list (1 is the newest) or by the start of its id, the newest match. For
/// `chat --resume`, which opens a session and changes nothing; a command that changes a session uses `resolve`. A
/// program that goes on with the newest session means its own.
pub fn pick(ctx: &Ctx, key: &str) -> Option<Value> {
    let all = load(ctx);
    if let Ok(n) = key.parse::<usize>() {
        if n == 1 && ctx.cfg[BY_SCRIPT] == true { return all.last().cloned(); }
        return numbered(&all, n);
    }
    all.into_iter().rev().find(|s| !key.is_empty() && s["id"].as_str().map(|id| id.starts_with(key)).unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree_ctx(tag: &str, ids: &[&str]) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-sessions-tree-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ctx = crate::config::load(&root);
        for id in ids {
            record(&ctx, id, id, 1, (1, 1)).unwrap();
        }
        ctx
    }

    fn parents(ctx: &Ctx) -> std::collections::BTreeMap<String, String> {
        list_json(ctx, false)["sessions"].as_array().unwrap().iter()
            .map(|r| (r["id"].as_str().unwrap().to_string(), r["parent"].as_str().unwrap().to_string())).collect()
    }

    #[test]
    fn the_euro_of_a_chat_from_before_the_right_cache_price_is_corrected_once() {
        let dir = std::env::temp_dir().join(format!("penelope-sessions-cacheprice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = Ctx { root: dir.clone(), cfg: json!({"prices": {"deepseek": [0.15, 0.6]}, "eur_per_usd": 1.0, "main": {"model": "deepseek-v4.1-flash-1214"}}) };
        // 1 million new, 10 million cached, 1 million out: 0.90 with a tenth, 0.78 with a fiftieth. Subagents took 0.50.
        let entry = |id: &str, eur: f64| json!({"id": id, "in": 1_000_000, "cached": 10_000_000, "out": 1_000_000, "eur": eur, "in_new": true});
        std::fs::write(dir.join("sessions.json"), json!([entry("api-a", 1.4), entry("api-other", 0.2), entry("cli", 1.4), entry("api-sonnet", 9.0), entry("api-unknown", 9.0)]).to_string()).unwrap();
        for (id, model) in [("api-a", "deepseek-v4.1-flash-1214"), ("api-other", "deepseek-v4.1-flash-1214"), ("api-sonnet", "claude-sonnet-5-6")] { save_history(&ctx, id, "openai", model, &[]); }
        let eur = |k: &str| all(&ctx).iter().map(|s| (s[k].as_f64().unwrap_or(0.0) * 100.0).round() as i64).collect::<Vec<_>>();
        assert_eq!((eur("eur"), eur("helpers_eur")), (vec![128, 20, 140, 900, 900], vec![50, 0, 0, 0, 0]));
        add_helpers(&ctx, "api-a", 0.25).unwrap();
        assert_eq!((eur("eur"), eur("helpers_eur")), (vec![128, 20, 140, 900, 900], vec![75, 0, 0, 0, 0]), "a stored entry is not corrected again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_entry_with_the_cache_in_its_input_shows_new_input_once() {
        let dir = std::env::temp_dir().join(format!("penelope-sessions-new-input-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = Ctx { root: dir.clone(), cfg: crate::config::default_config() };
        fs::write(dir.join("sessions.json"), json!([
            {"id": "api-deepseek", "started": 1, "in": 12_614_491, "cached": 12_436_928, "out": 68_039},
            {"id": "claude", "started": 2, "in": 20_000, "cached": 15_000, "out": 10},
        ]).to_string()).unwrap();
        let of = |id: &str| all(&ctx).into_iter().find(|s| s["id"] == id).unwrap()["in"].as_u64().unwrap();
        assert_eq!((of("api-deepseek"), of("claude")), (177_563, 20_000));
        // A write keeps the corrected number, and a new entry with little cache is left alone.
        record(&ctx, "api-fresh", "a task", 1, (50_000, 5)).unwrap();
        set_usage(&ctx, "api-fresh", 0, Some(20_000)).unwrap();
        assert_eq!((of("api-deepseek"), of("claude"), of("api-fresh")), (177_563, 20_000, 50_000));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn children_follow_their_parent_in_the_list() {
        let ctx = tree_ctx("order", &["a", "b", "c", "d"]);
        set_parent(&ctx, "d", "a", "suggested").unwrap();
        set_parent(&ctx, "b", "d", "hand_off").unwrap();
        let lines: Vec<String> = list(&ctx).lines().take(4).map(str::to_string).collect();
        assert!(lines[0].ends_with("c") && lines[1].ends_with(" a") && lines[2].ends_with("└ d") && lines[3].ends_with("  └ b"), "{:?}", lines);
        assert_eq!(parents(&ctx)["b"], "d");
        assert_eq!(list_json(&ctx, false)["sessions"].as_array().unwrap().iter().find(|r| r["id"] == "b").unwrap()["child_kind"], "hand_off");
    }

    #[test]
    fn loops_and_a_fourth_level_are_refused() {
        let ctx = tree_ctx("loop", &["a", "b", "c", "d"]);
        assert!(set_parent(&ctx, "a", "a", "x").is_err());
        set_parent(&ctx, "b", "a", "x").unwrap();
        assert!(set_parent(&ctx, "a", "b", "x").unwrap_err().contains("loop"));
        set_parent(&ctx, "c", "b", "x").unwrap();
        assert!(set_parent(&ctx, "d", "c", "x").unwrap_err().contains("3 levels"));
        assert!(set_parent(&ctx, "a", "d", "x").unwrap_err().contains("3 levels"), "a whole subtree counts");
        attach(&ctx, "d", "c", "hand_off").unwrap();
        assert_eq!(parents(&ctx)["d"], "b", "one level up where the tree is full");
    }

    #[test]
    fn a_deleted_parent_moves_its_children_up_and_an_archived_one_keeps_them() {
        let ctx = tree_ctx("gone", &["a", "b", "c"]);
        set_parent(&ctx, "b", "a", "x").unwrap();
        set_parent(&ctx, "c", "b", "x").unwrap();
        archive(&ctx, "b", true).unwrap();
        assert_eq!(parents(&ctx)["c"], "a", "shown one level up while the parent is archived");
        archive(&ctx, "b", false).unwrap();
        assert_eq!(parents(&ctx)["c"], "b");
        assert!(delete(&ctx, "b"));
        assert_eq!(parents(&ctx)["c"], "a");
        assert!(delete(&ctx, "a"));
        assert_eq!(parents(&ctx)["c"], "", "no parent is left: a normal session");
    }

    #[test]
    fn stamps_and_picks() {
        assert_eq!(stamp(0), "1970-01-01 00:00");
        assert_eq!(stamp(1_795_528_800), "2026-11-24 14:00");
        assert_eq!(stamp(951_782_400), "2000-02-29 00:00");
        let root = std::env::temp_dir().join(format!("penelope-sessions-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ctx = crate::config::load(&root);
        assert!(list(&ctx).starts_with("no sessions yet"));
        record(&ctx, "aaa-1", "first   request\nwith two lines", 1, (100, 10)).unwrap();
        record(&ctx, "bbb-2", "second request", 1, (50, 5)).unwrap();
        record(&ctx, "aaa-1", "ignored", 2, (300, 30)).unwrap();
        let text = list(&ctx);
        assert!(text.lines().next().unwrap().ends_with("first request with two lines") && text.contains("  2 turns"), "{}", text);
        assert_eq!(pick(&ctx, "1").unwrap()["id"], "aaa-1");
        assert_eq!(pick(&ctx, "bbb").unwrap()["turns"], 1);
        assert!(pick(&ctx, "3").is_none() && pick(&ctx, "zzz").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_corrupt_list_is_kept_and_never_overwritten() {
        let root = std::env::temp_dir().join(format!("penelope-sessions-corrupt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let ctx = crate::config::load(&root);
        let broken = "[{\"id\": \"old-1\", \"title\": \"a long talk\"";          // cut off in the middle
        fs::write(root.join("sessions.json"), broken).unwrap();
        let err = record(&ctx, "new-1", "next request", 1, (1, 1)).unwrap_err();
        assert!(err.contains("sessions.json cannot be read") && err.contains("sessions.json.bak"), "{}", err);
        assert_eq!(fs::read_to_string(root.join("sessions.json")).unwrap(), broken, "the corrupt file was replaced");
        assert_eq!(fs::read_to_string(root.join("sessions.json.bak")).unwrap(), broken);
        assert!(list(&ctx).contains("cannot be read"));
        assert!(!delete(&ctx, "old-1"));
        // Once the person removes the file, the next turn writes a new list.
        fs::remove_file(root.join("sessions.json")).unwrap();
        record(&ctx, "new-1", "next request", 1, (1, 1)).unwrap();
        assert_eq!(pick(&ctx, "1").unwrap()["id"], "new-1");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_list_that_is_no_utf8_is_kept_and_never_overwritten() {
        let root = std::env::temp_dir().join(format!("penelope-sessions-utf8-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let ctx = crate::config::load(&root);
        let broken: Vec<u8> = b"[{\"id\": \"old-1\", \"title\": \"\xff\xfe\"}]".to_vec();
        fs::write(root.join("sessions.json"), &broken).unwrap();
        let err = record(&ctx, "new-1", "next request", 1, (1, 1)).unwrap_err();
        assert!(err.contains("sessions.json cannot be read"), "{}", err);
        assert_eq!(fs::read(root.join("sessions.json")).unwrap(), broken, "the list was replaced");
        assert_eq!(fs::read(root.join("sessions.json.bak")).unwrap(), broken);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parallel_records_do_not_lose_an_entry() {
        let root = std::env::temp_dir().join(format!("penelope-sessions-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ctx = crate::config::load(&root);
        let handles: Vec<_> = (0..6).map(|i| {
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                for j in 0..4 {
                    record(&ctx, &format!("s-{}-{}", i, j), "x", 1, (1, 1)).unwrap();
                }
            })
        }).collect();
        for h in handles { h.join().unwrap(); }
        assert_eq!(all(&ctx).len(), 24);
        let _ = fs::remove_dir_all(&root);
    }

    fn two_sessions(tag: &str) -> (Ctx, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("penelope-sessions-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ctx = crate::config::load(&root);
        record_full(&ctx, "api-a", "first request", 2, (10, 5), 0.25, "code").unwrap();
        record(&ctx, "api-b", "second request", 1, (1, 1)).unwrap();
        let turn = |n: u32| vec![json!({"role": "user", "content": format!("q{}", n)}), json!({"role": "assistant", "content": format!("a{}", n)})];
        save_history(&ctx, "api-a", "openai", "gpt-x", &[turn(1), turn(2)].concat());
        save_transcript(&ctx, "api-a", &[json!({"role": "user", "text": "q1"}), json!({"role": "assistant", "text": "a1"}),
                                          json!({"role": "user", "text": "q2"}), json!({"role": "assistant", "text": "a2"})]);
        (ctx, root)
    }

    #[test]
    fn the_json_list_carries_title_cost_mode_and_the_archive_and_pin_flags() {
        let (ctx, root) = two_sessions("json");
        let j = list_json(&ctx, false);
        let a = j["sessions"].as_array().unwrap().iter().find(|s| s["id"] == "api-a").unwrap().clone();
        assert_eq!((a["title"].as_str(), a["turns"].as_u64(), a["cost_eur"].as_f64(), a["mode"].as_str(), a["archived"].as_bool(), a["pinned"].as_bool()),
                   (Some("first request"), Some(2), Some(0.25), Some("code"), Some(false), Some(false)));
        assert!(a["created"].as_u64().unwrap() > 0 && a["updated"].as_u64().unwrap() >= a["created"].as_u64().unwrap());
        assert_eq!((j["sessions"].as_array().unwrap().len(), j["archived"].as_u64()), (2, Some(0)));
        rename(&ctx, "api-a", "  Release   plan ").unwrap();
        assert!(rename(&ctx, "api-a", "  ").is_err() && rename(&ctx, "nope", "x").unwrap_err().contains("no session nope"));
        archive(&ctx, "api-b", true).unwrap();
        let hidden = list_json(&ctx, false);
        assert_eq!((hidden["sessions"].as_array().unwrap().len(), hidden["archived"].as_u64()), (1, Some(1)));
        assert_eq!(hidden["sessions"][0]["title"], "Release plan");
        assert_eq!(list_json(&ctx, true)["sessions"].as_array().unwrap().len(), 2);
        let text = list(&ctx);
        assert!(!text.contains("second request") && text.contains("1 archived session hidden"), "{}", text);
        assert!(list_with(&ctx, true).contains("second request") && list_with(&ctx, true).contains("[archived]"));
        archive(&ctx, "api-b", false).unwrap();
        pin(&ctx, "api-b", true).unwrap();
        let rows = list_json(&ctx, false);
        assert_eq!((rows["sessions"][0]["id"].as_str(), rows["sessions"][0]["pinned"].as_bool()), (Some("api-b"), Some(true)), "a pinned session comes first: {}", rows);
        assert!(list(&ctx).contains("[pinned]"));
        assert_eq!(all(&ctx).len(), 2, "all() still lists every session");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fork_copies_the_history_and_the_transcript_and_a_delete_removes_everything_of_a_session() {
        let (ctx, root) = two_sessions("fork");
        let copy = fork(&ctx, "api-a").unwrap();
        assert_ne!(copy, "api-a");
        let entry = pick(&ctx, &copy).unwrap();
        assert_eq!((entry["title"].as_str(), entry["fork_of"].as_str(), entry["turns"].as_u64()), (Some("first request (fork)"), Some("api-a"), Some(2)));
        assert_eq!(load_history(&ctx, &copy).unwrap().1.len(), 4);
        assert_eq!(load_transcript(&ctx, &copy).len(), 4);
        assert!(fork(&ctx, "nope").unwrap_err().contains("no session nope"));
        // a session of the claude command has no history to copy: its fork would be a blank chat with an orphan entry
        let before = all(&ctx).len();
        let refused = fork(&ctx, "api-b").unwrap_err();
        assert!(refused.starts_with("NOT forked.") && refused.contains("claude command"), "{}", refused);
        assert_eq!(all(&ctx).len(), before, "no entry was left behind");
        // undo records of the session go with it, the records of another session stay
        for (n, session) in [(1, "api-a"), (2, "api-b")] {
            let dir = ctx.root.join("undo").join(n.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("meta.json"), json!({"path": "x", "existed": false, "session": session, "turn": 1}).to_string()).unwrap();
        }
        assert!(!delete(&ctx, "") && !delete(&ctx, "nope"));
        assert!(delete(&ctx, "api-a"));
        assert!(pick(&ctx, "api-a").is_none() && load_history(&ctx, "api-a").is_none() && load_transcript(&ctx, "api-a").is_empty());
        assert!(!ctx.root.join("undo/1").exists() && ctx.root.join("undo/2").exists());
        assert!(pick(&ctx, &copy).is_some(), "the fork lives on");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cut_drops_the_request_and_what_follows_from_transcript_and_history() {
        let (ctx, root) = two_sessions("cut");
        // request 3 failed: it is in the transcript, the history holds no exchange for it
        let mut items = load_transcript(&ctx, "api-a");
        items.push(json!({"role": "user", "text": "q3 that failed"}));
        save_transcript(&ctx, "api-a", &items);
        assert!(cut_before(&ctx, "api-a", 3).unwrap_err().contains("holds 3 messages of the person"));
        assert_eq!(cut_before(&ctx, "api-a", 1).unwrap(), 2, "q2 and q3 leave");
        let (_, messages) = load_history(&ctx, "api-a").unwrap();
        assert_eq!((messages.len(), messages[1]["content"].as_str()), (2, Some("a1")), "only the answered turn 2 leaves the history");
        assert_eq!(load_transcript(&ctx, "api-a").len(), 2);
        assert_eq!(pick(&ctx, "api-a").unwrap()["turns"], 1);
        assert!(pick(&ctx, "api-a").unwrap().get("from_transcript").is_none(), "an endpoint session keeps its own history");
        assert!(cut_before(&ctx, "nope", 0).unwrap_err().contains("no session nope"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_claude_session_is_cut_and_forked_from_its_transcript() {
        let (ctx, root) = two_sessions("cutclaude");
        record(&ctx, "c0ffee-11", "read the plan", 2, (1, 1)).unwrap();
        let items = vec![json!({"k": "user", "t": "read the plan"}), json!({"k": "tool", "name": "read", "detail": "plan.md"}),
                         json!({"k": "reply", "t": "the plan has 3 steps"}), json!({"k": "user", "t": "do step 1"}), json!({"k": "reply", "t": "done"})];
        save_transcript(&ctx, "c0ffee-11", &items);
        // nothing answered would stay: refused, and the transcript is untouched
        assert!(cut_before(&ctx, "c0ffee-11", 0).unwrap_err().starts_with("NOT cut."));
        assert_eq!(load_transcript(&ctx, "c0ffee-11").len(), 5);
        // a fork before request 2 keeps request 1 with its answer; the original stays whole
        let copy = fork_at(&ctx, "c0ffee-11", 1).unwrap();
        assert_eq!((load_transcript(&ctx, &copy).len(), load_transcript(&ctx, "c0ffee-11").len()), (3, 5));
        let (kind, h) = load_history(&ctx, &copy).unwrap();
        assert_eq!((kind.as_str(), h.len(), h[0]["content"].as_str()), ("openai", 2, Some("read the plan")));
        assert!(h[1]["content"].as_str().unwrap().contains("(tools used: read)") && h[1]["content"].as_str().unwrap().ends_with("the plan has 3 steps"));
        let entry = pick(&ctx, &copy).unwrap();
        assert_eq!((entry["from_transcript"].as_bool(), entry["turns"].as_u64()), (Some(true), Some(1)));
        // the next turn carries the history: the resumed chat holds it
        assert_eq!(crate::backend::Chat::resume(&ctx, &entry).history().len(), 2);
        assert!(fork_at(&ctx, "c0ffee-11", 0).unwrap_err().starts_with("NOT forked."));
        assert_eq!(all(&ctx).iter().filter(|s| s["fork_of"].as_str() == Some("c0ffee-11")).count(), 1, "the failed fork left no entry");
        // in place: the session itself gets the history and the mark
        assert_eq!(cut_before(&ctx, "c0ffee-11", 1).unwrap(), 1);
        assert_eq!(load_history(&ctx, "c0ffee-11").unwrap().1.len(), 2);
        assert_eq!(pick(&ctx, "c0ffee-11").unwrap()["from_transcript"].as_bool(), Some(true));
        let refused = cli(&ctx, &["cut".into(), "api-a".into(), "1".into()]).unwrap_err();
        assert!(refused.starts_with("NOT cut.") && refused.contains("--yes"), "{}", refused);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fork_of_a_tainted_session_stays_tainted() {
        let (ctx, root) = two_sessions("forktaint");
        crate::gates::save_session(&ctx, "api-a", Some("fetch http://x.example"));
        let copy = fork(&ctx, "api-a").unwrap();
        assert_eq!(crate::gates::load_session(&ctx, &copy).as_deref(), Some("fetch http://x.example"));
        assert_eq!(crate::backend::Chat::resume(&ctx, &pick(&ctx, &copy).unwrap()).taint(), Some("fetch http://x.example"));
        crate::gates::save_session(&ctx, "api-a", None);
        assert_eq!(crate::gates::load_session(&ctx, &copy).as_deref(), Some("fetch http://x.example"), "the copy is its own file");
        let clean = fork(&ctx, "api-a").unwrap();
        assert!(crate::gates::load_session(&ctx, &clean).is_none(), "a clean session forks clean");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_run_a_program_started_stays_out_of_the_list_until_a_person_goes_on_with_it() {
        let dir = std::env::temp_dir().join(format!("penelope-sessions-byscript-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut ctx = Ctx { root: dir.clone(), cfg: json!({}) };
        record(&ctx, "api-mine", "fix the bar", 1, (1, 1)).unwrap();
        ctx.cfg[BY_SCRIPT] = json!(true);
        record(&ctx, "api-test", "This is a test run", 1, (1, 1)).unwrap();
        record(&ctx, "api-mine", "checked by a script", 2, (2, 2)).unwrap();
        let ids = |ctx: &Ctx, archived: bool| list_json(ctx, archived)["sessions"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(ids(&ctx, false), ["api-mine"], "a chat of the person stays one when a script goes on with it");
        assert_eq!(ids(&ctx, true), ["api-mine"], "the archive does not show the run either");
        assert!(!list(&ctx).contains("test run") && pick(&ctx, "api-test").is_some(), "its id still resumes it");
        ctx.cfg[BY_SCRIPT] = Value::Null;
        record(&ctx, "api-test", "go on", 2, (2, 2)).unwrap();
        assert_eq!(ids(&ctx, false).len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn runs_of_programs_push_no_chat_of_a_person_out_and_have_no_number() {
        let dir = std::env::temp_dir().join(format!("penelope-sessions-scriptcap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let entry = |id: String, script: bool| json!({"id": id, "title": id, "turns": 1, "last": 1, "script": script});
        let mut stored: Vec<Value> = (0..150).map(|n| entry(format!("mine-{}", n), false)).collect();
        stored.extend((0..49).map(|n| entry(format!("test-{}", n), true)));
        fs::write(dir.join("sessions.json"), json!(stored).to_string()).unwrap();
        let mut ctx = Ctx { root: dir.clone(), cfg: json!({}) };
        ctx.cfg[BY_SCRIPT] = json!(true);
        for id in ["test-0", "mine-0"] { save_transcript(&ctx, id, &[json!({"k": "user", "t": "hello"})]); }
        for n in 0..60 { record(&ctx, &format!("late-{}", n), "a test", 1, (1, 1)).unwrap(); }
        assert!(!transcript_path(&ctx, "test-0").exists() && transcript_path(&ctx, "mine-0").exists(), "a run that left the list leaves no files");
        let mine = |ctx: &Ctx| all(ctx).iter().filter(|s| s["id"].as_str().unwrap().starts_with("mine-")).count();
        assert_eq!((mine(&ctx), all(&ctx).len()), (150, 200));
        assert_eq!(pick(&ctx, "1").unwrap()["id"], "late-59", "a program goes on with its own run");
        ctx.cfg[BY_SCRIPT] = Value::Null;
        assert_eq!(pick(&ctx, "1").unwrap()["id"], "mine-149");
        assert_eq!(resolve(&ctx, "#1").unwrap()["id"], "mine-149");
        assert!(pick(&ctx, "151").is_none() && pick(&ctx, "0").is_none());
        assert_eq!(pick(&ctx, "late-59").unwrap()["id"], "late-59");
        let text = list(&ctx);
        assert!(text.contains("  1  ") && text.contains("mine-149") && !text.contains("late-") && !text.contains("hidden"), "{}", text);
        for n in 0..60 { record(&ctx, &format!("mine-new-{}", n), "a chat", 1, (1, 1)).unwrap(); }
        assert_eq!(mine(&ctx), 210, "a person keeps more than 200 chats");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_request_stays_out_of_a_history_that_is_built_again() {
        let user = |t: &str| json!({"k": "user", "t": t});
        let error = |t: &str| json!({"k": "error", "t": t});
        let turns = |items: Vec<Value>| history_from_turns(&items).iter().map(history_text).collect::<Vec<_>>().join("|");
        for refused in ["NOT sent. The hook `x` refused this prompt: no", "http://x answered with status 403: rule", "http://x answered with status 400: too long", "the model declined this request: refusal."] {
            assert_eq!(turns(vec![user("the secret words"), error(refused)]), "", "{}", refused);
            assert!(turns(vec![user("the long run"), json!({"k": "tool", "name": "read", "detail": "a.rs"}), error(refused)]).contains("the long run"), "{}", refused);
        }
        for sound in ["stopped", "http://x answered with status 500: down", "http://x answered with status 429: slow", "http://x gave no answer in 3 tries"] {
            assert!(turns(vec![user("the good words"), error(sound)]).contains("the good words"), "{}", sound);
        }
        assert!(turns(vec![user("the good words")]).contains("the good words"), "the program ended during the turn");
    }

    #[test]
    fn cutting_before_a_stopped_turn_takes_it_out_of_the_history_too() {
        let dir = std::env::temp_dir().join(format!("penelope-sessions-cutstopped-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = Ctx { root: dir.clone(), cfg: json!({}) };
        record(&ctx, "api-a", "q1", 1, (1, 1)).unwrap();
        save_transcript(&ctx, "api-a", &[json!({"k": "user", "t": "q1"}), json!({"k": "reply", "t": "a1"}), json!({"k": "user", "t": "q2"}), json!({"k": "error", "t": "stopped"}), json!({"k": "user", "t": "q3"}), json!({"k": "error", "t": "stopped"})]);
        let said = |r: &str, t: &str| json!({"role": r, "content": t});
        save_history(&ctx, "api-a", "openai", "m", &[said("user", "q1"), said("assistant", "a1"), said("user", "[Penelope context]\n[The person's request]\nq2"), said("assistant", "(stopped)"), said("user", "q3"), said("assistant", "(stopped)")]);
        assert_eq!(cut_before(&ctx, "api-a", 1).unwrap(), 2);
        assert_eq!(load_history(&ctx, "api-a").unwrap().1.len(), 2, "only the answered turn is left");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn editing_after_a_failed_turn_cuts_the_transcript_and_leaves_the_turn_before_in_the_history() {
        let (ctx, root) = two_sessions("editfail");
        // turn 3 failed: its request is in the transcript, the history does not hold it
        let mut items = load_transcript(&ctx, "api-a");
        items.push(json!({"role": "user", "text": "q3 that failed"}));
        save_transcript(&ctx, "api-a", &items);
        edit_last_user(&ctx, "api-a", "q3 again").unwrap();
        let (_, messages) = load_history(&ctx, "api-a").unwrap();
        assert_eq!((messages.len(), messages[2]["content"].as_str()), (4, Some("q2")), "turn 2 is still there");
        let items = load_transcript(&ctx, "api-a");
        assert_eq!((items.len(), items[4]["text"].as_str()), (5, Some("q3 again")));
        assert_eq!(pick(&ctx, "api-a").unwrap()["turns"], 2, "the failed turn was never counted");
        // the history message of the last turn may carry a block of messages from other sessions before the text
        let framed = json!({"role": "user", "content": "[Messages from other sessions]\n- from x: y\n\n[The person's request]\nq3 again"});
        save_history(&ctx, "api-a", "openai", "gpt-x", &[messages.clone(), vec![framed, json!({"role": "assistant", "content": "a3"})]].concat());
        edit_last_user(&ctx, "api-a", "q3 third").unwrap();
        assert_eq!(load_history(&ctx, "api-a").unwrap().1.len(), 4, "the matching turn is cut");
        assert_eq!(load_transcript(&ctx, "api-a")[4]["text"], "q3 third");
        assert_eq!(pick(&ctx, "api-a").unwrap()["turns"], 1);
        // the terminal interface stores its items as {k, t}
        save_transcript(&ctx, "api-a", &[json!({"k": "user", "t": "q1"}), json!({"k": "reply", "t": "a1"}), json!({"k": "user", "t": "q2"})]);
        edit_last_user(&ctx, "api-a", "q2 b").unwrap();
        assert_eq!(load_transcript(&ctx, "api-a")[2]["t"], "q2 b");
        assert_eq!(load_history(&ctx, "api-a").unwrap().1.len(), 2, "q2 matched and was cut");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn editing_the_last_message_cuts_the_history_before_it_and_the_transcript_after_it() {
        let (ctx, root) = two_sessions("edit");
        edit_last_user(&ctx, "api-a", "  q2 but better ").unwrap();
        let (kind, messages) = load_history(&ctx, "api-a").unwrap();
        assert_eq!((kind.as_str(), messages.len(), messages[1]["content"].as_str()), ("openai", 2, Some("a1")));
        let items = load_transcript(&ctx, "api-a");
        assert_eq!(items.len(), 3);
        assert_eq!((items[2]["role"].as_str(), items[2]["text"].as_str()), (Some("user"), Some("q2 but better")));
        assert_eq!(pick(&ctx, "api-a").unwrap()["turns"], 1);
        assert!(edit_last_user(&ctx, "api-a", " ").is_err() && edit_last_user(&ctx, "nope", "x").unwrap_err().contains("no session nope"));
        let err = edit_last_user(&ctx, "api-b", "x").unwrap_err();
        assert!(err.contains("no transcript messages"), "{}", err);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_resume_gets_back_the_context_and_the_cache_count_of_its_session() {
        let (ctx, dir) = two_sessions("resume-usage");
        record_full(&ctx, "u1", "count it", 1, (900, 10), 0.1, "code").unwrap();
        save_history(&ctx, "u1", "openai", "m", &[json!({"role": "user", "content": "x".repeat(400)})]);
        let entry = |id: &str| all(&ctx).into_iter().find(|s| s["id"] == id).unwrap();
        let old = crate::backend::Chat::resume(&ctx, &entry("u1"));
        assert!(old.context_tokens() >= 100, "an old session: estimated from its history");
        set_usage(&ctx, "u1", 1234, Some(700)).unwrap();
        let chat = crate::backend::Chat::resume(&ctx, &entry("u1"));
        assert_eq!((chat.context_tokens(), chat.cached_tokens), (1234, 700));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_title_of_a_session_skips_the_injected_rule_block() {
        let (ctx, dir) = two_sessions("block-title");
        record(&ctx, "t1", "[KI-CORTEX LEITPLANKEN]\n- be brief\n\nFix the parser", 1, (1, 1)).unwrap();
        assert_eq!(all(&ctx).into_iter().find(|s| s["id"] == "t1").unwrap()["title"], "Fix the parser");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_key_names_one_session_a_prefix_two_sessions_share_is_an_error_and_a_line_number_needs_a_hash() {
        let root = std::env::temp_dir().join(format!("penelope-sessions-resolve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ctx = crate::config::load(&root);
        for (id, title) in [("api-1a", "older"), ("api-1b", "newer"), ("zeta-2", "other")] {
            record(&ctx, id, title, 1, (1, 1)).unwrap();
        }
        let args = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        let err = cli(&ctx, &args("delete api-1 --yes")).unwrap_err();
        assert!(err.starts_with("2 sessions start with api-1:") && err.contains("api-1a") && err.contains("api-1b"), "{}", err);
        assert!(pick(&ctx, "api-1a").is_some() && pick(&ctx, "api-1b").is_some(), "nothing was deleted");
        for verb in ["rename", "archive", "pin", "fork"] {
            assert!(cli(&ctx, &args(&format!("{} api-1 x", verb))).unwrap_err().contains("2 sessions start with"), "{}", verb);
        }
        assert_eq!(resolve(&ctx, "api-1a").unwrap()["id"], "api-1a");
        assert_eq!(resolve(&ctx, "zeta").unwrap()["id"], "zeta-2", "a prefix only one session has");
        assert_eq!(resolve(&ctx, "#1").unwrap()["id"], "zeta-2");
        assert_eq!(resolve(&ctx, "#3").unwrap()["id"], "api-1a");
        assert!(resolve(&ctx, "#4").is_err() && resolve(&ctx, "#0").is_err() && resolve(&ctx, "#x").is_err());
        assert!(resolve(&ctx, "1").unwrap_err().contains("no session 1"), "a bare number is no line number");
        assert!(cli(&ctx, &args("delete 1 --yes")).unwrap_err().contains("no session 1"));
        assert!(cli(&ctx, &args("delete #3 --yes")).unwrap().contains("api-1a deleted"));
        assert!(pick(&ctx, "api-1a").is_none() && pick(&ctx, "api-1b").is_some());
        assert_eq!(pick(&ctx, "api-1").unwrap()["id"], "api-1b", "resuming a chat still takes the newest match");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_commands_take_a_number_or_an_id_and_delete_needs_a_yes() {
        let (ctx, root) = two_sessions("cli");
        let args = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        assert!(cli(&ctx, &[]).unwrap().contains("second request"));
        assert!(cli(&ctx, &args("rename #2 New name here")).unwrap().contains("session api-a renamed"));
        assert_eq!(pick(&ctx, "api-a").unwrap()["title"], "New name here");
        assert!(cli(&ctx, &args("pin api-b")).unwrap().contains("pinned") && cli(&ctx, &args("unpin api-b")).unwrap().contains("unpinned"));
        assert!(cli(&ctx, &args("archive #1")).unwrap().contains("archived"));
        assert!(!cli(&ctx, &args("list")).unwrap().contains("second request"), "an archived session is left out of the list");
        assert!(cli(&ctx, &args("--all")).unwrap().contains("[archived]"));
        assert!(cli(&ctx, &args("unarchive #1")).unwrap().contains("back in the list"));
        assert!(cli(&ctx, &args("fork api-a")).unwrap().contains("forked as api-"));
        assert!(cli(&ctx, &args("fork api-b")).unwrap_err().contains("claude command"), "api-b has no history to copy");
        let refused = cli(&ctx, &args("delete api-b")).unwrap_err();
        assert!(refused.contains("NOT deleted") && refused.contains("--yes") && pick(&ctx, "api-b").is_some(), "{}", refused);
        assert!(cli(&ctx, &args("delete api-b --yes")).unwrap().contains("deleted") && pick(&ctx, "api-b").is_none());
        assert!(cli(&ctx, &args("rename")).unwrap_err().contains("usage") && cli(&ctx, &args("pin zzz")).unwrap_err().contains("no session zzz"));
        assert!(cli(&ctx, &args("explode")).unwrap_err().contains("unknown sessions command"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_running_state_of_a_gone_process_shows_as_stopped() {
        let alive = json!({"state": "running", "state_pid": std::process::id()});
        assert_eq!(state_of(&alive), "running");
        let gone = json!({"state": "running", "state_pid": 999_999_999u64}); // no process has it
        assert_eq!(state_of(&gone), "stopped");
        assert_eq!(state_of(&json!({})), "done", "an old entry");
        assert_eq!(state_of(&json!({"state": "failed"})), "failed");
    }

    #[test]
    fn a_turn_whose_window_was_closed_is_booked_once_on_the_next_start() {
        let root = std::env::temp_dir().join(format!("penelope-lost-turn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut cfg = crate::config::default_config();
        cfg["prices"]["deepseek-v4.1-flash"] = json!([1.0, 2.0]);
        let ctx = Ctx { root: root.clone(), cfg };
        for id in ["lost", "live"] { record_full(&ctx, id, "a long run", 1, (100, 10), 0.5, "code").unwrap(); set_usage(&ctx, id, 900, Some(40)).unwrap(); }
        note_turn(&ctx, "live", json!({"model": "deepseek-v4.1-flash", "in": 7, "cached": 0, "out": 7, "context": 7}));
        note_turn(&ctx, "lost", json!({"claude": false, "model": "deepseek-v4.1-flash", "in": 1_000_000, "cached": 1_000_000, "out": 500_000, "context": 217_454, "helpers_eur": 0.25}));
        let path = turn_note_path(&ctx, "lost").unwrap();
        fs::write(&path, fs::read_to_string(&path).unwrap().replace(&format!("\"pid\":{}", std::process::id()), "\"pid\":999999999")).unwrap();
        assert_eq!(crate::cost::today_eur(&ctx), 0.0);
        assert_eq!(book_lost_turns_now(&ctx), 1);
        let lead = crate::cost::today_eur(&ctx);
        assert!(lead > 0.5, "{}", lead);
        let of = |id: &str| all(&ctx).into_iter().find(|s| s["id"] == id).unwrap();
        let s = of("lost");
        assert_eq!((s["in"].as_u64(), s["cached"].as_u64(), s["out"].as_u64(), s["context"].as_u64()), (Some(1_000_100), Some(1_000_040), Some(500_010), Some(900)), "no message of the turn is left, so the context is the one before it");
        let price = |tokens_in: f64| (tokens_in + 0.5 * 2.0) * ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
        assert!((lead - price(1.02)).abs() < 1e-9, "a cache read of DeepSeek costs a fiftieth: {}", lead);
        assert!((s["eur"].as_f64().unwrap() - 0.5 - 0.25 - lead).abs() < 1e-9, "{}", s);
        assert_eq!(of("live")["context"].as_u64(), Some(900), "a turn of a living process books itself");
        assert_eq!(book_lost_turns_now(&ctx), 0, "once");
        assert_eq!(crate::cost::today_eur(&ctx), lead);
        clear_turn_note(&ctx, "live");
        assert!(!turn_note_path(&ctx, "live").unwrap().exists());
        assert!(turn_note_path(&ctx, "../x").is_none());
        let _ = fs::remove_dir_all(&root);
    }
}
