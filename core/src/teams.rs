//! Teams of agents and their chat.
//!
//! A team is a named list of stored agents (`.penelope/teams/NAME.json`). Its members talk to each other in one chat
//! file, `.penelope/teams/NAME/chat.krk`: append-only, one line per message, written under a lock. Outside a team an
//! agent has no tool that reaches another agent.
//!
//! Line format, a Kerkis variant (docs/TEAMS.md):
//! `KRK:1|M:12|T:1764590000|F:alice|R:bob|K:ask|X:run the tests first?`
//! M is the number of the message, T the unix time, F the sender, R the receiver (`*` for everyone), K the kind
//! (ask, ans, info, done, block) and X the text: at most 300 characters from `team_post` or a session, at most 1,200 for
//! the closing text of a turn, which the harness posts as the message of that member (`post_answer`). A `|`, a `\` or a
//! line break in the text is escaped as in `proof.rs`. The model never writes the line: `team_post` takes receiver, kind
//! and text, the harness adds the rest.
//! `team_read` hands back only the lines for the reader, in the shorter form `alice ask: run the tests first?`
//! (`alice done *: ...` when the line is for everyone).
//!
//! The readable view `chat.md` is made by a fixed local decoder after every append, with no model. A line the decoder
//! cannot read is marked and keeps its raw text; `penelope teams translate` may ask the weaker model for those lines.
//!
//! Team messages are model output. `team_read` has origin level 0 in `gates.rs`, so an agent or session that read
//! one cannot start a risky call without the person's yes.

use crate::config::Ctx;
use crate::i18n::{pick, Lang};
use crate::proof::{escape, split_fields};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

pub const KINDS: [&str; 5] = ["ask", "ans", "info", "done", "block"];
pub const TEXT_MAX: usize = 300;
/// The closing text of a member turn is a message of the group chat: longer than a tool line, still one screen at most.
pub const ANSWER_MAX: usize = 1200;
/// A message the person typed. Every member reads it whole.
pub const PERSON_MAX: usize = 4000;
pub const READ_DEFAULT: usize = 12;
pub const READ_MAX: usize = 30;
/// The chat of one team stops here; the person archives it before it goes on.
pub const CHAT_MAX_LINES: usize = 5000;

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 32 && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

pub fn teams_dir(ctx: &Ctx) -> PathBuf {
    ctx.root.join("teams")
}

fn team_file(ctx: &Ctx, name: &str) -> PathBuf {
    teams_dir(ctx).join(format!("{}.json", name))
}

pub fn team_dir(ctx: &Ctx, name: &str) -> PathBuf {
    teams_dir(ctx).join(name)
}

pub fn chat_path(ctx: &Ctx, name: &str) -> PathBuf {
    team_dir(ctx, name).join("chat.krk")
}

pub fn readable_path(ctx: &Ctx, name: &str) -> PathBuf {
    team_dir(ctx, name).join("chat.md")
}

fn lock(ctx: &Ctx) -> Result<crate::fslock::Lock, String> {
    let dir = teams_dir(ctx);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create the teams folder: {}", e))?;
    crate::fslock::Lock::take(&dir, "teams.lock")
}

fn write_json(path: &std::path::Path, v: &Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    }
    crate::fslock::write_atomic(path, serde_json::to_string_pretty(v).unwrap_or_default().as_bytes()).map_err(|e| format!("cannot write {}: {}", path.display(), e))
}

// ---------------------------------------------------------------------------------------------------------------
// The team records
// ---------------------------------------------------------------------------------------------------------------

/// The stored record of a team, or None.
pub fn load(ctx: &Ctx, name: &str) -> Option<Value> {
    if !valid_name(name) {
        return None;
    }
    fs::read_to_string(team_file(ctx, name)).ok().and_then(|t| serde_json::from_str(&t).ok())
}

pub fn exists(ctx: &Ctx, name: &str) -> bool {
    load(ctx, name).is_some()
}

pub fn members(ctx: &Ctx, name: &str) -> Vec<String> {
    load(ctx, name).and_then(|t| t["members"].as_array().map(|a| a.iter().filter_map(|m| m.as_str().map(String::from)).collect())).unwrap_or_default()
}

/// The names of the teams that hold this agent.
pub fn teams_of(ctx: &Ctx, agent: &str) -> Vec<String> {
    let mut out: Vec<String> = names(ctx).into_iter().filter(|t| members(ctx, t).iter().any(|m| m == agent)).collect();
    out.sort();
    out
}

fn names(ctx: &Ctx) -> Vec<String> {
    let Ok(rd) = fs::read_dir(teams_dir(ctx)) else { return Vec::new() };
    let mut out: Vec<String> = rd.flatten().filter_map(|e| {
        let p = e.path();
        (p.extension().and_then(|s| s.to_str()) == Some("json")).then(|| p.file_stem().map(|s| s.to_string_lossy().to_string())).flatten()
    }).filter(|n| valid_name(n)).collect();
    out.sort();
    out
}

fn check_agent(ctx: &Ctx, agent: &str) -> Result<(), String> {
    match crate::agents::entry(ctx, agent) {
        None => Err(format!("NOT done. No stored agent '{}'. penelope agents lists them.", agent)),
        Some(a) if a["archived"].as_bool().unwrap_or(false) => Err(format!("NOT done. Agent '{}' is archived.", agent)),
        Some(_) => Ok(()),
    }
}

/// Creates a team of at least two stored agents. `created_by` is `person` or the session that asked.
pub fn create(ctx: &Ctx, name: &str, members: &[String], created_by: &str) -> Result<Value, String> {
    if !valid_name(name) {
        return Err("NOT created. A team name is 1 to 32 lower case letters, digits, _ or -.".to_string());
    }
    let mut list: Vec<String> = Vec::new();
    for m in members.iter().map(|m| m.trim().trim_start_matches('$').to_lowercase()).filter(|m| !m.is_empty()) {
        if !list.contains(&m) {
            list.push(m);
        }
    }
    if list.len() < 2 {
        return Err("NOT created. A team needs at least two different agents.".to_string());
    }
    for m in &list {
        check_agent(ctx, m)?;
    }
    let _l = lock(ctx)?;
    if exists(ctx, name) {
        return Err(format!("NOT created. A team named '{}' exists.", name));
    }
    let team = json!({"name": name, "members": list, "created_by": created_by, "created_at": now()});
    write_json(&team_file(ctx, name), &team)?;
    let _ = fs::create_dir_all(team_dir(ctx, name));
    let _ = fs::write(chat_path(ctx, name), "");
    let _ = render_all(ctx, name);
    Ok(team)
}

/// Changes a stored team record under the lock. Used for the switch of a persistent team.
pub(crate) fn patch(ctx: &Ctx, name: &str, f: impl FnOnce(&mut Value)) -> Result<(), String> {
    let _l = lock(ctx)?;
    let mut team = load(ctx, name).ok_or_else(|| format!("NOT done. No team '{}'.", name))?;
    f(&mut team);
    write_json(&team_file(ctx, name), &team)
}

pub fn add_member(ctx: &Ctx, name: &str, agent: &str) -> Result<Value, String> {
    let agent = agent.trim().trim_start_matches('$').to_lowercase();
    check_agent(ctx, &agent)?;
    let _l = lock(ctx)?;
    let mut team = load(ctx, name).ok_or_else(|| format!("NOT done. No team '{}'.", name))?;
    let mut list = members(ctx, name);
    if list.contains(&agent) {
        return Err(format!("NOT done. '{}' is in team '{}' already.", agent, name));
    }
    list.push(agent);
    team["members"] = json!(list);
    write_json(&team_file(ctx, name), &team)?;
    let _ = render_all(ctx, name);
    Ok(team)
}

pub fn remove_member(ctx: &Ctx, name: &str, agent: &str) -> Result<Value, String> {
    let agent = agent.trim().trim_start_matches('$').to_lowercase();
    let _l = lock(ctx)?;
    let mut team = load(ctx, name).ok_or_else(|| format!("NOT done. No team '{}'.", name))?;
    let mut list = members(ctx, name);
    if !list.contains(&agent) {
        return Err(format!("NOT done. '{}' is not in team '{}'.", agent, name));
    }
    if list.len() <= 2 {
        return Err(format!("NOT done. Team '{}' keeps at least two members. penelope teams rm {} deletes it.", name, name));
    }
    list.retain(|m| *m != agent);
    team["members"] = json!(list);
    write_json(&team_file(ctx, name), &team)?;
    let _ = render_all(ctx, name);
    Ok(team)
}

/// Deletes the team with its chat.
pub fn delete(ctx: &Ctx, name: &str) -> Result<(), String> {
    let persistent = crate::blobservice::Target::Team(name.to_string());
    if crate::blobservice::persist_of(ctx, &persistent).on {
        crate::blobservice::switch_off(ctx, &crate::blobservice::RealSystem, &persistent)?;
    }
    let _l = lock(ctx)?;
    if !exists(ctx, name) {
        return Err(format!("NOT done. No team '{}'.", name));
    }
    let _ = fs::remove_file(team_file(ctx, name));
    let _ = fs::remove_dir_all(team_dir(ctx, name));
    Ok(())
}

/// Takes a removed agent out of every team. A team that falls below two members is deleted.
pub fn forget_agent(ctx: &Ctx, agent: &str) {
    for t in teams_of(ctx, agent) {
        if members(ctx, &t).len() <= 2 {
            let _ = delete(ctx, &t);
        } else {
            let _ = remove_member(ctx, &t, agent);
        }
    }
}

pub fn lines_count(ctx: &Ctx, name: &str) -> usize {
    fs::read_to_string(chat_path(ctx, name)).map(|t| t.lines().filter(|l| !l.trim().is_empty()).count()).unwrap_or(0)
}

/// The list the desktop shows: `{"teams": [{name, members, created_by, created_at, messages}]}`.
pub fn list_json(ctx: &Ctx) -> Value {
    let teams: Vec<Value> = names(ctx).into_iter().filter_map(|n| {
        let mut t = load(ctx, &n)?;
        t["messages"] = json!(lines_count(ctx, &n));
        t["chat_md"] = json!(readable_path(ctx, &n).to_string_lossy());
        Some(t)
    }).collect();
    json!({"teams": teams})
}

pub fn show_json(ctx: &Ctx, name: &str) -> Result<Value, String> {
    let mut t = load(ctx, name).ok_or_else(|| format!("No team '{}'.", name))?;
    t["messages"] = json!(lines_count(ctx, name));
    t["chat_krk"] = json!(chat_path(ctx, name).to_string_lossy());
    t["chat_md"] = json!(readable_path(ctx, name).to_string_lossy());
    Ok(t)
}

pub fn list_text(ctx: &Ctx) -> String {
    let names = names(ctx);
    if names.is_empty() {
        return "no team yet. penelope teams new NAME --members a,b\n".to_string();
    }
    let mut out = String::new();
    for n in names {
        out.push_str(&format!("{}  members: {}  messages: {}\n", n, members(ctx, &n).join(", "), lines_count(ctx, &n)));
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// The chat line
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub id: u64,
    pub t: u64,
    pub from: String,
    pub to: String,
    pub kind: String,
    pub text: String,
}

impl Line {
    /// True when the line gets a sleeping member woken. A line of a member to everyone (`*`) wakes only as a question:
    /// answers, infos and a `done` or `block` are read at the next turn of a member, but they start none. Without this
    /// rule each answer to a question for all woke every other member, and their answers woke the first again, up to the
    /// round limit of the pump. A line of the person (a session or `person`) always wakes, a line to one member wakes.
    pub fn wakes(&self) -> bool {
        self.of_person() || self.to != "*" || self.kind == "ask"
    }

    /// True for a line the person wrote: from a session (`session-…`) or the person directly.
    pub fn of_person(&self) -> bool {
        self.from.starts_with("session-") || self.from == "person"
    }
}

/// The stored line, without a line break.
pub fn format_line(l: &Line) -> String {
    format!("KRK:1|M:{}|T:{}|F:{}|R:{}|K:{}|X:{}", l.id, l.t, escape(&l.from), escape(&l.to), escape(&l.kind), escape(&l.text))
}

/// The line a reader gets from `team_read`: `from kind: text`, and `from kind *: text` when the line is for everyone.
/// The reader knows its own name, so the receiver is left out; version, number and time are left out too. Field keys
/// and `|` cost one token each on a model's tokenizer, so this form needs about a tenth of the tokens of the stored line.
/// A long message of a member is cut to `TEXT_MAX` characters here: every member pays for what it reads. The person's words
/// stay whole.
pub fn view_line(l: &Line) -> String {
    format!("{} {}{}: {}", l.from, l.kind, if l.to == "*" { " *" } else { "" }, clip(&one_line(&l.text), if l.of_person() { PERSON_MAX } else { TEXT_MAX }))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `max` characters, cut at the end of a sentence or else of a word, with an ellipsis when something is left out.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max.saturating_sub(2)).collect();
    let half = head.len() / 2;
    let end = head.rfind(['.', '!', '?', '\n']).map(|i| i + 1).filter(|i| *i > half)
        .or_else(|| head.rfind(' ').filter(|i| *i > half)).unwrap_or(head.len());
    format!("{} …", head[..end].trim_end())
}

/// The text without the own name in front (`code-guardian: …`, `**Code Guardian:** …`): the chat shows the sender.
fn without_own_name<'a>(name: &str, text: &'a str) -> &'a str {
    let plain = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    let text = text.trim();
    match text.split_once(':') {
        Some((head, rest)) if head.chars().count() <= name.chars().count() + 8 && !plain(name).is_empty() && plain(head) == plain(name) => {
            let rest = rest.trim_start_matches(['*', '_']).trim();
            if rest.is_empty() { text } else { rest }
        }
        _ => text,
    }
}

pub fn parse_line(raw: &str) -> Result<Line, String> {
    let (mut v, mut m, mut t, mut f, mut r, mut k, mut x) = (None, None, None, None, None, None, None);
    for field in split_fields(raw.trim_end_matches(['\n', '\r']))? {
        let (key, value) = field.split_once(':').ok_or_else(|| format!("field without a key: {}", field))?;
        let slot = match key {
            "KRK" => &mut v,
            "M" => &mut m,
            "T" => &mut t,
            "F" => &mut f,
            "R" => &mut r,
            "K" => &mut k,
            "X" => &mut x,
            other => return Err(format!("unknown key {}", other)),
        };
        if slot.is_some() {
            return Err(format!("key {} appears twice", key));
        }
        *slot = Some(value.to_string());
    }
    if v.as_deref() != Some("1") {
        return Err("not a KRK:1 line".to_string());
    }
    let need = |o: Option<String>, k: &str| o.ok_or_else(|| format!("missing field {}", k));
    let kind = need(k, "K")?;
    if !KINDS.contains(&kind.as_str()) {
        return Err(format!("unknown kind {}", kind));
    }
    Ok(Line {
        id: need(m, "M")?.parse().map_err(|_| "M is no number".to_string())?,
        t: need(t, "T")?.parse().map_err(|_| "T is no number".to_string())?,
        from: need(f, "F")?, to: need(r, "R")?, kind, text: need(x, "X")?,
    })
}

/// Every readable line of the chat. A broken line is skipped here and shown by `render_all`.
pub fn read_lines(ctx: &Ctx, team: &str) -> Vec<Line> {
    fs::read_to_string(chat_path(ctx, team)).map(|t| parse_chat(&t)).unwrap_or_default()
}

/// The lines of a raw chat text. A line that does not parse, such as a half line at the start of a tail, is left out.
pub fn parse_chat(text: &str) -> Vec<Line> {
    text.lines().filter_map(|l| parse_line(l).ok()).collect()
}

/// True when `l` only closes the message right before it: a `done` of the same sender that names no number and no path.
/// Chats from before 25.12.2026 have one after each answer.
fn closes_only(before: Option<&Line>, l: &Line) -> bool {
    l.kind == "done" && l.text.chars().count() <= 160 && !l.text.contains(|c: char| c.is_ascii_digit() || c == '/')
        && before.is_some_and(|p| p.from == l.from && p.kind != "ask")
}

/// The chat as people read it: no own name in front of a text and no status line right after an answer.
pub fn chat_view(lines: &[Line]) -> Vec<Line> {
    lines.iter().enumerate().filter(|(i, l)| !closes_only(i.checked_sub(1).map(|p| &lines[p]), l))
        .map(|(_, l)| Line { text: without_own_name(&l.from, &l.text).to_string(), ..l.clone() }).collect()
}

/// The identity of a session in a chat: `session-` and 8 hex digits of the session id (a hash, because ids are long).
pub fn session_label(ctx: &Ctx) -> String {
    let id = ctx.cfg["_session"].as_str().map(str::to_string).filter(|s| !s.is_empty())
        .or_else(|| Some(crate::gates::live_session()).filter(|s| !s.is_empty()))
        .or_else(|| std::env::var("PENELOPE_SESSION").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "main".to_string());
    label_of(&id)
}

pub fn label_of(session_id: &str) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for b in session_id.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    format!("session-{:08x}", h)
}

fn clean_text(text: &str) -> Result<String, String> {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.is_empty() {
        return Err("NOT posted. The text is empty.".to_string());
    }
    let (masked, _) = crate::privacy::mask(&one);
    if masked.chars().count() > TEXT_MAX {
        return Err(format!("NOT posted. A team message is at most {} characters. Write the detail to a file and post its path.", TEXT_MAX));
    }
    Ok(masked)
}

/// Adds one line to the chat of a team and renders it into `chat.md`. `from` is a member or a `session-` label.
pub fn post(ctx: &Ctx, team: &str, from: &str, to: &str, kind: &str, text: &str) -> Result<u64, String> {
    post_from(ctx, team, from, to, kind, clean_text(without_own_name(from, text))?, false)
}

/// The closing text of a member turn as its message in the group chat. It keeps its line breaks and is cut, never refused.
/// A text that says nothing (`-`) is not posted: a member that was woken by another member may have nothing to add.
pub fn post_answer(ctx: &Ctx, team: &str, from: &str, to: &str, text: &str) -> Result<Option<u64>, String> {
    let text = without_own_name(from, text);
    if !text.chars().any(char::is_alphanumeric) && !text.chars().any(|c| c as u32 > 0x2600) {
        return Ok(None);
    }
    let (masked, _) = crate::privacy::mask(&tidy_lines(text));
    post_from(ctx, team, from, to, "ans", clip(&masked, ANSWER_MAX), false).map(Some)
}

/// A message the person typed, from the window, the phone page or the terminal (`from` is a session label). It keeps its
/// line breaks. The tools of a model write with `post`.
pub fn post_person(ctx: &Ctx, team: &str, from: &str, to: &str, kind: &str, text: &str) -> Result<u64, String> {
    let (masked, _) = crate::privacy::mask(&tidy_lines(text));
    if masked.is_empty() {
        return Err("NOT posted. The text is empty.".to_string());
    }
    if masked.chars().count() > PERSON_MAX {
        return Err(format!("NOT posted. A message to a team is at most {} characters. Put the rest in a file and name its path.", PERSON_MAX));
    }
    post_from(ctx, team, from, to, kind, masked, false)
}

/// The lines without spaces at their ends and with at most one empty line in a row.
fn tidy_lines(text: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for l in text.lines().map(str::trim_end) {
        if !l.is_empty() || lines.last().is_some_and(|p| !p.is_empty()) {
            lines.push(l);
        }
    }
    lines.join("\n").trim().to_string()
}

/// True when `member` already wrote its message to `to` after line `since`, with `team_post`. For everyone (`*`) that is a
/// line to `*` or to a session that asks nothing, for one member any line to that member.
pub fn said_since(ctx: &Ctx, team: &str, member: &str, since: u64, to: &str) -> bool {
    read_lines(ctx, team).iter().any(|l| {
        l.id > since && l.from == member && if to == "*" { (l.to == "*" || l.to.starts_with("session-")) && l.kind != "ask" } else { l.to == to }
    })
}

/// The sender of the lines the harness writes itself, such as the `block` line of a failed member turn. No agent can
/// post under this name: `post` accepts members and sessions only.
pub const HARNESS: &str = "penelope";

/// One line from Penelope itself to the members (`*`) or to one of them.
pub fn post_harness(ctx: &Ctx, team: &str, to: &str, kind: &str, text: &str) -> Result<u64, String> {
    post_from(ctx, team, HARNESS, to, kind, clean_text(text)?, true)
}

fn post_from(ctx: &Ctx, team: &str, from: &str, to: &str, kind: &str, text: String, harness: bool) -> Result<u64, String> {
    let list = members(ctx, team);
    if list.is_empty() {
        return Err(format!("NOT posted. No team '{}'.", team));
    }
    if !harness && (from == HARNESS || (!list.iter().any(|m| m == from) && !from.starts_with("session-") && !from.starts_with("factory-"))) {
        return Err(format!("NOT posted. '{}' is not in team '{}'.", from, team));
    }
    let to = to.trim();
    let to = if to.is_empty() { "*" } else { to };
    if to != "*" && !list.iter().any(|m| m == to) && !to.starts_with("session-") {
        return Err(format!("NOT posted. '{}' is not in team '{}'. Members: {}. * means everyone.", to, team, list.join(", ")));
    }
    if to == from {
        return Err("NOT posted. A message to yourself goes nowhere.".to_string());
    }
    if !KINDS.contains(&kind) {
        return Err(format!("NOT posted. The kind is one of {}.", KINDS.join(", ")));
    }
    let dir = team_dir(ctx, team);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create the team folder: {}", e))?;
    let _l = crate::fslock::Lock::take(&dir, "chat.lock")?;
    let path = chat_path(ctx, team);
    let raw = fs::read_to_string(&path).unwrap_or_default();
    if raw.lines().count() >= CHAT_MAX_LINES {
        return Err(format!("NOT posted. The chat of '{}' has {} lines. Archive chat.krk first.", team, CHAT_MAX_LINES));
    }
    let id = raw.lines().rev().find_map(|l| parse_line(l).ok()).map(|l| l.id).unwrap_or(0) + 1;
    let line = Line { id, t: now(), from: from.to_string(), to: to.to_string(), kind: kind.to_string(), text };
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| format!("cannot write the chat: {}", e))?;
        if !raw.is_empty() && !raw.ends_with('\n') {
            let _ = f.write_all(b"\n");
        }
        writeln!(f, "{}", format_line(&line)).map_err(|e| format!("cannot write the chat: {}", e))?;
    }
    append_readable(ctx, team, &line);
    Ok(id)
}

// ---------------------------------------------------------------------------------------------------------------
// Reading with a cursor per reader
// ---------------------------------------------------------------------------------------------------------------

fn cursors_path(ctx: &Ctx, team: &str) -> PathBuf {
    team_dir(ctx, team).join("cursors.json")
}

fn cursor_of(ctx: &Ctx, team: &str, reader: &str) -> u64 {
    fs::read_to_string(cursors_path(ctx, team)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v[reader].as_u64()).unwrap_or(0)
}

fn addressed(l: &Line, reader: &str) -> bool {
    l.from != reader && (l.to == "*" || l.to == reader)
}

/// The lines for `reader` that came after its last read, at most `max`, and the cursor value that marks them read. The
/// cursor is not written: `read_for` writes it at once, the pump writes it (`set_cursor`) only after the turn that got
/// the lines has succeeded.
pub fn peek_for(ctx: &Ctx, team: &str, reader: &str, max: usize) -> Result<(Vec<Line>, u64), String> {
    if !exists(ctx, team) {
        return Err(format!("NOT read. No team '{}'.", team));
    }
    let max = max.clamp(1, READ_MAX);
    let dir = team_dir(ctx, team);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let _l = crate::fslock::Lock::take(&dir, "chat.lock")?;
    let from = cursor_of(ctx, team, reader);
    let all = read_lines(ctx, team);
    let mut out = Vec::new();
    let mut moved = from;
    let mut more = false;
    for l in all.iter().filter(|l| l.id > from) {
        if !addressed(l, reader) {
            if !more {
                moved = l.id;
            }
            continue;
        }
        if out.len() >= max {
            more = true;
            continue;
        }
        moved = l.id;
        out.push(l.clone());
    }
    Ok((out, moved))
}

/// Moves the cursor of `reader` to `to`. It never moves back, so a second reader call that already went further wins.
pub fn set_cursor(ctx: &Ctx, team: &str, reader: &str, to: u64) -> Result<(), String> {
    let dir = team_dir(ctx, team);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let _l = crate::fslock::Lock::take(&dir, "chat.lock")?;
    if to <= cursor_of(ctx, team, reader) {
        return Ok(());
    }
    let mut v: Value = fs::read_to_string(cursors_path(ctx, team)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}));
    v[reader] = json!(to);
    write_json(&cursors_path(ctx, team), &v)
}

/// The lines for `reader` that came after its last read, at most `max`. The cursor moves past the lines it returned
/// (and past lines not meant for the reader), so a second call returns the rest or nothing.
pub fn read_for(ctx: &Ctx, team: &str, reader: &str, max: usize) -> Result<Vec<Line>, String> {
    let (out, moved) = peek_for(ctx, team, reader, max)?;
    set_cursor(ctx, team, reader, moved)?;
    Ok(out)
}

/// How many lines wait for `reader`, without moving the cursor.
pub fn unread_for(ctx: &Ctx, team: &str, reader: &str) -> usize {
    let from = cursor_of(ctx, team, reader);
    read_lines(ctx, team).iter().filter(|l| l.id > from && addressed(l, reader)).count()
}

/// How many unread lines for `reader` wake it (`Line::wakes`), without moving the cursor.
pub fn wake_count_for(ctx: &Ctx, team: &str, reader: &str) -> usize {
    let from = cursor_of(ctx, team, reader);
    read_lines(ctx, team).iter().filter(|l| l.id > from && addressed(l, reader) && l.wakes()).count()
}

// ---------------------------------------------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------------------------------------------

fn sarg(a: &Value, k: &str) -> String {
    a[k].as_str().unwrap_or("").trim().to_string()
}

/// The team an agent speaks in: the one named, or its only team.
fn team_for_agent(ctx: &Ctx, agent: &str, named: &str) -> Result<String, String> {
    let mine = teams_of(ctx, agent);
    if !named.is_empty() {
        let named = named.to_lowercase();
        return if mine.contains(&named) { Ok(named) } else { Err(format!("NOT done. You are not in team '{}'.", named)) };
    }
    match mine.len() {
        0 => Err("NOT done. You are in no team, so you have no team chat.".to_string()),
        1 => Ok(mine[0].clone()),
        _ => Err(format!("NOT done. You are in several teams ({}). Name one in the argument team.", mine.join(", "))),
    }
}

/// The kind of a `team_post` line. Without one, a line to a member is info and a line to everyone is ask, which wakes
/// the members: an answer or info to `*` only waits for the next turn of each member (`Line::wakes`).
fn default_kind(to: &str, kind: &str) -> String {
    if !kind.is_empty() { kind.to_string() } else if to == "*" { "ask".to_string() } else { "info".to_string() }
}

/// `team_post`: an agent writes one compact line to its team.
pub fn tool_post(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let actor = crate::cursor::current();
    if actor.kind != "agent" {
        return Err("NOT called. team_post is a tool of agents in a team. A session writes with team_send.".to_string());
    }
    let team = team_for_agent(ctx, &actor.name, &sarg(a, "team"))?;
    let to = sarg(a, "to");
    let kind = default_kind(&to, &sarg(a, "kind"));
    let id = post(ctx, &team, &actor.name, &to, &kind, &sarg(a, "text"))?;
    crate::agentchat::activity(ctx, &actor.name, "talking", &format!("{} {}", team, kind));
    Ok(format!("M:{}", id))
}

/// `team_read`: an agent reads its unread lines; a session names the team and reads as itself.
pub fn tool_read(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let actor = crate::cursor::current();
    let n = a["n"].as_u64().map(|n| n as usize).unwrap_or(READ_DEFAULT);
    let (team, reader) = if actor.kind == "agent" {
        (team_for_agent(ctx, &actor.name, &sarg(a, "team"))?, actor.name.clone())
    } else {
        let team = sarg(a, "team").to_lowercase();
        if team.is_empty() {
            return Err("NOT called. Name the team in the argument team.".to_string());
        }
        (team, session_label(ctx))
    };
    let lines = read_for(ctx, &team, &reader, n)?;
    if actor.kind == "agent" {
        crate::agentchat::activity(ctx, &actor.name, "reading", &format!("{} chat", team));
    }
    if lines.is_empty() {
        return Ok("none".to_string());
    }
    let left = unread_for(ctx, &team, &reader);
    let mut out: Vec<String> = lines.iter().map(view_line).collect();
    if left > 0 {
        out.push(format!("+{} more", left));
    }
    Ok(out.join("\n"))
}

/// `team_send`: a session writes one line to a team, as `session-<hash>`, and wakes the members it names.
pub fn tool_send(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let actor = crate::cursor::current();
    if actor.kind == "agent" {
        return Err("NOT called. An agent has no team_send. It writes with team_post inside its own team.".to_string());
    }
    let team = sarg(a, "team").to_lowercase();
    let kind = if sarg(a, "kind").is_empty() { "ask".to_string() } else { sarg(a, "kind") };
    let from = session_label(ctx);
    let id = post(ctx, &team, &from, &sarg(a, "to"), &kind, &sarg(a, "text"))?;
    crate::agentchat::wake_team(ctx, &team);
    Ok(format!("M:{} sent to team {} as {}. The members answer in the chat; team_read reads the answers.", id, team, from))
}

/// `team_create`: creates a new team of existing stored agents so callers can coordinate multi-agent tasks.
pub fn tool_create(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let actor = crate::cursor::current();
    let team = sarg(a, "team").if_empty_then(|| sarg(a, "name")).to_lowercase();
    let members: Vec<String> = a["members"]
        .as_array()
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).map(|s| s.trim().trim_start_matches('$').to_lowercase()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let who = if actor.kind == "agent" { actor.name.clone() } else if actor.kind == "factory" { format!("factory-{}", actor.name) } else { "person".to_string() };
    create(ctx, &team, &members, &who)?;
    Ok(format!("Created team {} with {} member(s): {}.", team, members.len(), members.join(", ")))
}

/// `team_add`: adds an existing stored agent to an existing team (lead/session only).
pub fn tool_add(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let actor = crate::cursor::current();
    if actor.kind == "agent" {
        return Err("NOT called. An agent cannot modify team membership. Use a session or orchestrator.".to_string());
    }
    let team = sarg(a, "team").if_empty_then(|| sarg(a, "name")).to_lowercase();
    let agent = sarg(a, "agent").if_empty_then(|| sarg(a, "member")).trim_start_matches('$').to_lowercase();
    if team.is_empty() || agent.is_empty() {
        return Err("NOT done. team and agent are required.".to_string());
    }
    add_member(ctx, &team, &agent)?;
    Ok(format!("Added ${} to team {}. Members: {}.", agent, team, members(ctx, &team).join(", ")))
}

/// `team_remove`: removes an agent from an existing team (lead/session only; team keeps at least 2 members).
pub fn tool_remove(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let actor = crate::cursor::current();
    if actor.kind == "agent" {
        return Err("NOT called. An agent cannot modify team membership. Use a session or orchestrator.".to_string());
    }
    let team = sarg(a, "team").if_empty_then(|| sarg(a, "name")).to_lowercase();
    let agent = sarg(a, "agent").if_empty_then(|| sarg(a, "member")).trim_start_matches('$').to_lowercase();
    if team.is_empty() || agent.is_empty() {
        return Err("NOT done. team and agent are required.".to_string());
    }
    remove_member(ctx, &team, &agent)?;
    Ok(format!("Removed ${} from team {}. Members: {}.", agent, team, members(ctx, &team).join(", ")))
}

trait StrIfEmpty {
    fn if_empty_then(self, f: impl FnOnce() -> String) -> String;
}
impl StrIfEmpty for String {
    fn if_empty_then(self, f: impl FnOnce() -> String) -> String {
        if self.is_empty() { f() } else { self }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The decoder: chat.krk to chat.md, no model
// ---------------------------------------------------------------------------------------------------------------

pub fn kind_word(kind: &str, lang: Lang) -> &'static str {
    match (kind, lang) {
        ("ask", Lang::En) => "Question", ("ask", Lang::De) => "Frage", ("ask", Lang::Es) => "Pregunta",
        ("ans", Lang::En) => "Answer", ("ans", Lang::De) => "Antwort", ("ans", Lang::Es) => "Respuesta",
        ("info", _) => "Info",
        ("done", Lang::En) => "Done", ("done", Lang::De) => "Fertig", ("done", Lang::Es) => "Hecho",
        ("block", Lang::En) => "Blocked", ("block", Lang::De) => "Blockiert", ("block", Lang::Es) => "Bloqueado",
        (_, Lang::En) => "Message", (_, Lang::De) => "Nachricht", (_, Lang::Es) => "Mensaje",
    }
}

/// Abbreviations the decoder expands, whole words only.
pub const ABBREVIATIONS: &[(&str, &str)] = &[
    ("ack", "acknowledged"), ("asap", "as soon as possible"), ("blk", "blocked"), ("cb", "callback"), ("cfg", "configuration"),
    ("chk", "check"), ("ci", "continuous integration"), ("cmd", "command"), ("ctx", "context"), ("dbg", "debug"),
    ("dep", "dependency"), ("deps", "dependencies"), ("dir", "directory"), ("env", "environment"), ("eta", "estimated time of arrival"),
    ("err", "error"), ("fn", "function"), ("impl", "implementation"), ("init", "initialize"), ("lgtm", "looks good to me"),
    ("msg", "message"), ("nack", "not acknowledged"), ("params", "parameters"), ("pls", "please"), ("pr", "pull request"),
    ("ptr", "pointer"), ("rdy", "ready"), ("ref", "reference"), ("repo", "repository"), ("req", "request"), ("res", "response"),
    ("ret", "return"), ("src", "source"), ("tbd", "to be decided"), ("thx", "thanks"), ("tmp", "temporary"), ("upd", "update"),
    ("wip", "work in progress"), ("wrt", "with respect to"),
];

/// The same abbreviations with German expansions. The short forms are the ones the models write in every language.
pub const ABBREVIATIONS_DE: &[(&str, &str)] = &[
    ("ack", "best\u{e4}tigt"), ("asap", "so schnell wie m\u{f6}glich"), ("blk", "blockiert"), ("cb", "Callback"), ("cfg", "Konfiguration"),
    ("chk", "pr\u{fc}fen"), ("ci", "kontinuierliche Integration"), ("cmd", "Befehl"), ("ctx", "Kontext"), ("dbg", "Debug"),
    ("dep", "Abh\u{e4}ngigkeit"), ("deps", "Abh\u{e4}ngigkeiten"), ("dir", "Verzeichnis"), ("env", "Umgebung"), ("eta", "gesch\u{e4}tzte Dauer"),
    ("err", "Fehler"), ("fn", "Funktion"), ("impl", "Implementierung"), ("init", "initialisieren"), ("lgtm", "sieht gut aus"),
    ("msg", "Nachricht"), ("nack", "nicht best\u{e4}tigt"), ("params", "Parameter"), ("pls", "bitte"), ("pr", "Pull Request"),
    ("ptr", "Zeiger"), ("rdy", "bereit"), ("ref", "Referenz"), ("repo", "Repository"), ("req", "Anfrage"), ("res", "Antwort"),
    ("ret", "R\u{fc}ckgabe"), ("src", "Quelle"), ("tbd", "noch offen"), ("thx", "danke"), ("tmp", "tempor\u{e4}r"), ("upd", "Aktualisierung"),
    ("wip", "in Arbeit"), ("wrt", "bez\u{fc}glich"),
];

/// The same abbreviations with Spanish expansions.
pub const ABBREVIATIONS_ES: &[(&str, &str)] = &[
    ("ack", "recibido"), ("asap", "lo antes posible"), ("blk", "bloqueado"), ("cb", "callback"), ("cfg", "configuraci\u{f3}n"),
    ("chk", "comprobar"), ("ci", "integraci\u{f3}n continua"), ("cmd", "comando"), ("ctx", "contexto"), ("dbg", "depuraci\u{f3}n"),
    ("dep", "dependencia"), ("deps", "dependencias"), ("dir", "directorio"), ("env", "entorno"), ("eta", "tiempo estimado"),
    ("err", "error"), ("fn", "funci\u{f3}n"), ("impl", "implementaci\u{f3}n"), ("init", "inicializar"), ("lgtm", "se ve bien"),
    ("msg", "mensaje"), ("nack", "no recibido"), ("params", "par\u{e1}metros"), ("pls", "por favor"), ("pr", "pull request"),
    ("ptr", "puntero"), ("rdy", "listo"), ("ref", "referencia"), ("repo", "repositorio"), ("req", "solicitud"), ("res", "respuesta"),
    ("ret", "retorno"), ("src", "origen"), ("tbd", "por decidir"), ("thx", "gracias"), ("tmp", "temporal"), ("upd", "actualizaci\u{f3}n"),
    ("wip", "en curso"), ("wrt", "respecto a"),
];

pub fn abbreviations(lang: Lang) -> &'static [(&'static str, &'static str)] {
    match lang {
        Lang::En => ABBREVIATIONS,
        Lang::De => ABBREVIATIONS_DE,
        Lang::Es => ABBREVIATIONS_ES,
    }
}

const WORDS_DE: &str = "ich habe den dem der die das des und oder nicht ist sind wurde wurden fertig frage antwort bitte danke datei dateien fehler \
lauf l\u{e4}uft lesen schreiben pr\u{fc}fen test tests teste \u{e4}ndern \u{e4}nderung neue neuer neues alten alle jetzt sp\u{e4}ter heute morgen bereit blockiert warte wartet \
erledigt gemacht gefunden suche suchen starte start stopp ende ordner pfad zeile zeilen funktion klasse modul wert werte name namen liste eintrag \
schl\u{fc}ssel karte text wort worte nachricht team mitglied aufgabe ziel plan schritt ergebnis bericht status zustand offen geschlossen hinzu entfernt \
gel\u{f6}scht erstellt aktualisiert ge\u{e4}ndert pr\u{fc}fung genehmigt abgelehnt zusammengef\u{fc}hrt zweig projekt einstellung option befehl werkzeug modell eingabe \
ausgabe absturz h\u{e4}ngt langsam schnell klein gro\u{df} lang kurz einfach schwer klar sauber gut schlecht richtig falsch wahr leer voll fehlt vorhanden \
unbekannt bekannt vielleicht wahrscheinlich noch schon bald immer nie oft manchmal wirklich fast zwischen durch ohne innerhalb weil seit w\u{e4}hrend \
bis mit von zu aus bei nach vor \u{fc}ber unter auf in an um f\u{fc}r gegen ein eine einen einem einer eines kein keine ja nein ok sie wir ihr er es mein dein \
sein haben hat hatte war waren wird werden kann k\u{f6}nnen muss m\u{fc}ssen soll sollen will wollen repariert gr\u{fc}n rot parser lauf";

const WORDS_ES: &str = "he arreglado el la los las un una unos unas y o no es son fue fueron listo pregunta respuesta por favor gracias archivo archivos \
error ejecuci\u{f3}n ejecuta leer escribir revisar comprobar prueba pruebas cambiar cambio nuevo nueva nuevos viejo todo todos ahora luego hoy ma\u{f1}ana \
bloqueado espera esperando hecho hecha encontrado buscar busca inicio empezar parar fin carpeta ruta l\u{ed}nea l\u{ed}neas funci\u{f3}n clase m\u{f3}dulo valor \
valores nombre lista entrada clave mapa texto palabra mensaje equipo miembro tarea objetivo plan paso resultado informe estado abierto cerrado \
a\u{f1}adir eliminado borrado creado actualizado cambiado revisi\u{f3}n aprobado rechazado fusionado rama proyecto ajuste opci\u{f3}n comando herramienta \
modelo salida fallo cuelga lento r\u{e1}pido peque\u{f1}o grande largo corto simple dif\u{ed}cil claro limpio bueno malo correcto falso verdadero vac\u{ed}o \
lleno falta presente desconocido conocido quiz\u{e1} probablemente todav\u{ed}a ya pronto siempre nunca realmente casi entre sin dentro porque desde \
mientras hasta con de a en por para sobre bajo contra s\u{ed} me te se nos yo t\u{fa} \u{e9}l ella nosotros mi tu su tengo tiene ten\u{ed}a ser era eran ser\u{e1} \
puede pueden debe deben quiere quieren verde rojo parser";

const WORDS: &str = "a i am an and are as at be by do go if in is it me my no of ok on or so to up us we you the for not but can all any \
one two three four five six ten new old now how why who what when where which this that then than them they there their these those with from into onto \
over have has had was were been will would should could must may might also just only more most some such each other about after again before \
below above under same very done did does make made take took give gave get got put set let see saw say said ask asked answer answers reply \
tell told need needs want wants use used using try tried find found look looked work worked works fix fixed fixes bug bugs test tests tested \
run ran running runs build built builds check checked checks pass passed passes fail failed fails error errors file files read write wrote written \
edit edited code line lines function functions method methods class module modules parser parse parsed parsing lexer token tokens syntax tree \
node nodes data value values name names type types list lists item items key keys map maps string strings number numbers text word words \
message messages chat team member members agent agents task tasks goal plan step steps result results report reports status state ready \
blocked block waiting wait next last first second third final start started stop stopped end ended open opened close closed add added remove \
removed delete deleted create created update updated change changed changes review reviewed approve approved reject rejected merge merged \
commit commits branch branches push pushed pull request requests repo project folder folders path paths dir directory config setting settings \
option options flag flags command commands tool tools model models prompt prompts input output inputs outputs log logs debug trace panic \
crash crashed hang stuck slow fast quick quickly small large big long short simple hard easy clear clean good bad best better worse right \
wrong true false yes null none empty full missing present exists exist found unknown known known please thanks sorry hello hi bye ok okay \
sure maybe perhaps probably likely unlikely again still already yet soon later today tomorrow before during while until because since so \
if else unless although though however therefore thus hence both either neither many much few little less least enough every always never \
often sometimes usually really actually mainly mostly almost nearly about around between among through across along against without within \
output input stdout stderr stdin env var vars let mut pub struct enum impl trait use mod crate cargo rust python java script json yaml toml \
html css http https url api server client request response header body query post get put patch delete head port host local remote \
cache memory disk time date day days week hour hours minute minutes second seconds today version versions release released deploy deployed \
install installed package packages library libraries dependency dependencies compile compiled compiler linker lint linted format formatted \
doc docs documentation readme comment comments todo note notes idea ideas question questions problem problems issue issues solution solutions \
reason reasons cause caused effect effects risk risks safe unsafe secure security secret secrets token password user users person people \
session sessions page pages screen button click clicked type typed press pressed scroll window browser tab tabs link links image images \
table tables row rows column columns field fields record records index indexes search searched query queries filter filtered sort sorted \
count counted total sum average min max first last head tail left right top bottom up down in out on off yes no only both alone together";

/// The words the decoder knows: the English ones always (code and tool names are English in every chat) and the words
/// of the chat language.
fn dictionary(lang: Lang) -> &'static HashSet<&'static str> {
    static EN: OnceLock<HashSet<&'static str>> = OnceLock::new();
    static DE: OnceLock<HashSet<&'static str>> = OnceLock::new();
    static ES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    let en = || -> HashSet<&'static str> { WORDS.split_whitespace().collect() };
    match lang {
        Lang::En => EN.get_or_init(en),
        Lang::De => DE.get_or_init(|| en().into_iter().chain(WORDS_DE.split_whitespace()).collect()),
        Lang::Es => ES.get_or_init(|| en().into_iter().chain(WORDS_ES.split_whitespace()).collect()),
    }
}

/// What the decoder made of one message text.
#[derive(Clone, Debug, PartialEq)]
pub struct Decoded {
    pub text: String,
    /// False when the text could not be decoded; `text` then holds the raw text.
    pub readable: bool,
    /// What the decoder did: `spaces`, `dots`, `camel`, `joined`, `abbreviations`; empty when the text was fine.
    pub changes: Vec<&'static str>,
}

const FILE_EXTENSIONS: &[&str] = &["rs", "md", "json", "toml", "txt", "py", "js", "ts", "sh", "yml", "yaml", "lock", "com", "org", "net", "io", "dev",
    "html", "css", "c", "h", "cpp", "go", "java", "log", "csv", "xml", "sql", "png", "jpg", "pdf", "krk", "exe", "de", "eu", "ai"];

fn alpha(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphabetic())
}

fn is_plain_token(tok: &str) -> bool {
    tok.contains('/') || tok.contains('\\') || tok.contains('@') || tok.contains("://") || tok.starts_with('$') || tok.starts_with('`')
}

/// Splits `a.b.c` into words when it is clearly a chain of words and no file name, number or address.
fn split_dots(tok: &str) -> Option<Vec<String>> {
    if is_plain_token(tok) || !tok.contains('.') {
        return None;
    }
    let parts: Vec<&str> = tok.split('.').collect();
    if parts.iter().any(|p| p.is_empty()) || !parts.iter().all(|p| alpha(p) || (p.chars().all(|c| c.is_alphanumeric()) && p.chars().any(|c| c.is_alphabetic()))) {
        return None;
    }
    let last = parts[parts.len() - 1].to_lowercase();
    if parts.len() >= 3 && !(parts[0].eq_ignore_ascii_case("www")) {
        return Some(parts.iter().map(|p| p.to_string()).collect());
    }
    if parts.len() == 2 && !FILE_EXTENSIONS.contains(&last.as_str()) && parts[0].chars().count() >= 3 && parts[1].chars().count() >= 3 {
        return Some(parts.iter().map(|p| p.to_string()).collect());
    }
    None
}

fn split_camel(tok: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = tok.chars().collect();
    if chars.len() < 6 || !chars.iter().all(|c| c.is_alphanumeric()) {
        return None;
    }
    let (mut words, mut cur) = (Vec::new(), String::new());
    for (i, c) in chars.iter().enumerate() {
        if i > 0 && c.is_uppercase() && (chars[i - 1].is_lowercase() || chars[i - 1].is_ascii_digit()) {
            words.push(std::mem::take(&mut cur));
        }
        cur.push(*c);
    }
    words.push(cur);
    (words.len() >= 3).then_some(words)
}

/// Splits a lower case run of letters into dictionary words with the fewest words; None when it does not fit.
fn segment(run: &str, dict: &HashSet<&str>) -> Option<Vec<String>> {
    let chars: Vec<char> = run.chars().collect();
    let n = chars.len();
    if n == 0 || n > 120 {
        return None;
    }
    // best[i] = (words, singles) for the prefix of length i
    let mut best: Vec<Option<(usize, usize, usize)>> = vec![None; n + 1];
    best[0] = Some((0, 0, 0));
    for i in 1..=n {
        for j in i.saturating_sub(16)..i {
            let Some((w, s, _)) = best[j] else { continue };
            let piece: String = chars[j..i].iter().collect();
            if !dict.contains(piece.as_str()) {
                continue;
            }
            let cand = (w + 1, s + usize::from(i - j == 1), j);
            if best[i].map(|b| (cand.0, cand.1) < (b.0, b.1)).unwrap_or(true) {
                best[i] = Some(cand);
            }
        }
    }
    best[n]?;
    let (mut out, mut i) = (Vec::new(), n);
    while i > 0 {
        let (_, _, j) = best[i]?;
        out.push(chars[j..i].iter().collect::<String>());
        i = j;
    }
    out.reverse();
    Some(out)
}

fn expand_abbreviations(words: &mut [String], lang: Lang) -> bool {
    let mut changed = false;
    for w in words.iter_mut() {
        let (core, tail): (String, String) = {
            let t = w.trim_end_matches(|c: char| ".,;:!?".contains(c));
            (t.to_string(), w[t.len()..].to_string())
        };
        if let Some((_, long)) = abbreviations(lang).iter().find(|(s, _)| core.eq_ignore_ascii_case(s)) {
            *w = format!("{}{}", long, tail);
            changed = true;
        }
    }
    changed
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) if f.is_lowercase() => f.to_uppercase().collect::<String>() + c.as_str(),
        _ => s.to_string(),
    }
}

/// The decoder with English abbreviations and words.
pub fn decode_text(raw: &str) -> Decoded {
    decode_text_in(raw, Lang::En)
}

/// The decoder. Deterministic, no model, no network. `lang` picks the expansions of the abbreviations and the words
/// that a run of letters without spaces may be cut into.
pub fn decode_text_in(raw: &str, lang: Lang) -> Decoded {
    let raw_trim = raw.trim();
    let unreadable = |changes: Vec<&'static str>| Decoded { text: raw_trim.to_string(), readable: false, changes };
    if raw_trim.is_empty() {
        return unreadable(Vec::new());
    }
    let mut changes: Vec<&'static str> = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    if raw_trim.split_whitespace().count() == 1 && raw_trim.chars().count() >= 12 && !is_plain_token(raw_trim) {
        // One long run without spaces: dots, underscores, hyphens, camel case or words run together.
        let tok = raw_trim;
        let sep: Vec<String> = tok.split(['.', '_', '-', ';', ',', ':']).filter(|p| !p.is_empty()).map(String::from).collect();
        if sep.len() >= 3 || (sep.len() == 2 && tok.contains('.')) {
            changes.push(if tok.contains('.') { "dots" } else { "spaces" });
            for p in sep {
                match split_camel(&p) {
                    Some(w) => tokens.extend(w),
                    None => tokens.push(p),
                }
            }
        } else if let Some(w) = split_camel(tok) {
            changes.push("camel");
            tokens = w;
        } else if tok.chars().all(|c| c.is_alphabetic()) {
            match segment(&tok.to_lowercase(), dictionary(lang)) {
                Some(w) => {
                    changes.push("joined");
                    tokens = w;
                }
                None => return unreadable(Vec::new()),
            }
        } else {
            tokens = vec![tok.to_string()];
        }
        // A piece that is neither a word of the dictionary, nor a number, nor short is a code the decoder cannot read.
        let dict = dictionary(lang);
        let junk = tokens.iter().filter(|t| {
            let l = t.to_lowercase();
            !(dict.contains(l.as_str()) || l.chars().all(|c| c.is_ascii_digit()) || abbreviations(lang).iter().any(|(s, _)| *s == l))
        }).count();
        if junk * 2 >= tokens.len() {
            return unreadable(Vec::new());
        }
    } else {
        for tok in raw_trim.split_whitespace() {
            let (core, tail): (&str, &str) = {
                let t = tok.trim_end_matches(|c: char| ".,;:!?".contains(c));
                (t, &tok[t.len()..])
            };
            if let Some(words) = split_dots(core) {
                if !changes.contains(&"dots") {
                    changes.push("dots");
                }
                let n = words.len();
                for (i, w) in words.into_iter().enumerate() {
                    tokens.push(if i + 1 == n { format!("{}{}", w, tail) } else { w });
                }
            } else if core.chars().count() > 40 && !is_plain_token(core) && !core.contains('-') && !core.contains('_') {
                return unreadable(Vec::new());
            } else {
                tokens.push(tok.to_string());
            }
        }
    }
    if expand_abbreviations(&mut tokens, lang) {
        changes.push("abbreviations");
    }
    let mut text = tokens.join(" ");
    if changes.iter().any(|c| matches!(*c, "dots" | "joined" | "camel" | "spaces")) {
        text = capitalize(&text);
        if !text.ends_with(['.', '!', '?', ':']) {
            text.push('.');
        }
    }
    Decoded { text, readable: true, changes }
}

/// One markdown line of the readable chat, in the language of the config.
pub fn render_line(l: &Line, translation: Option<&str>, lang: Lang) -> String {
    let who = |n: &str| if n == "*" { pick(lang, "all", "alle", "todos").to_string() } else { n.to_string() };
    let when = crate::sessions::stamp(l.t);
    let head = format!("**{}** · {} → {} · {}", when, who(&l.from), who(&l.to), kind_word(&l.kind, lang));
    let d = decode_text_in(&one_line(&l.text), lang);
    let body = match (d.readable, translation) {
        (true, _) => d.text,
        (false, Some(t)) => format!("{} *({})*", t.split_whitespace().collect::<Vec<_>>().join(" "), pick(lang, "translated", "übersetzt", "traducido")),
        (false, None) => format!("⚠ {}: `{}`", pick(lang, "unreadable, raw text", "nicht lesbar, Rohtext", "ilegible, texto original"), l.text.replace('`', "'")),
    };
    format!("{} · {}", head, body)
}

fn header(ctx: &Ctx, team: &str) -> String {
    let members = members(ctx, team).join(", ");
    match crate::i18n::of(&ctx.cfg) {
        Lang::En => format!("# Team chat {}\n\nMembers: {}. Raw file: chat.krk. This file is made after every message without a model. A line with ⚠ could not be read; `penelope teams translate {}` can translate it.\n\n", team, members, team),
        Lang::De => format!("# Team-Chat {}\n\nMitglieder: {}. Rohdatei: chat.krk. Diese Datei entsteht nach jeder Nachricht ohne Modell. Eine Zeile mit ⚠ konnte nicht gelesen werden; `penelope teams translate {}` kann sie übersetzen.\n\n", team, members, team),
        Lang::Es => format!("# Chat del equipo {}\n\nMiembros: {}. Archivo original: chat.krk. Este archivo se crea tras cada mensaje sin modelo. Una línea con ⚠ no se pudo leer; `penelope teams translate {}` puede traducirla.\n\n", team, members, team),
    }
}

fn translations(ctx: &Ctx, team: &str) -> Value {
    fs::read_to_string(team_dir(ctx, team).join("translations.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}))
}

fn append_readable(ctx: &Ctx, team: &str, l: &Line) {
    let path = readable_path(ctx, team);
    let mut text = fs::read_to_string(&path).unwrap_or_default();
    if text.is_empty() {
        text = header(ctx, team);
    }
    text.push_str(&render_line(l, None, crate::i18n::of(&ctx.cfg)));
    text.push_str("\n\n");
    let _ = crate::fslock::write_atomic(&path, text.as_bytes());
}

/// Writes the whole readable view again from `chat.krk` and the stored translations.
pub fn render_all(ctx: &Ctx, team: &str) -> Result<String, String> {
    if !exists(ctx, team) {
        return Err(format!("No team '{}'.", team));
    }
    let tr = translations(ctx, team);
    let raw = fs::read_to_string(chat_path(ctx, team)).unwrap_or_default();
    let mut out = header(ctx, team);
    let lang = crate::i18n::of(&ctx.cfg);
    for (i, raw_line) in raw.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        match parse_line(raw_line) {
            Ok(l) => out.push_str(&render_line(&l, tr[l.id.to_string()].as_str(), lang)),
            Err(e) => out.push_str(&match lang {
                Lang::En => format!("⚠ Line {} unreadable ({}), raw text: `{}`", i + 1, e, raw_line.replace('`', "'")),
                Lang::De => format!("⚠ Zeile {} nicht lesbar ({}), Rohtext: `{}`", i + 1, e, raw_line.replace('`', "'")),
                Lang::Es => format!("⚠ Línea {} ilegible ({}), texto original: `{}`", i + 1, e, raw_line.replace('`', "'")),
            }),
        }
        out.push_str("\n\n");
    }
    let path = readable_path(ctx, team);
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    crate::fslock::write_atomic(&path, out.as_bytes()).map_err(|e| format!("cannot write chat.md: {}", e))?;
    Ok(out)
}

/// The lines the decoder could not read and no translation holds.
pub fn marked_lines(ctx: &Ctx, team: &str) -> Vec<Line> {
    let tr = translations(ctx, team);
    let lang = crate::i18n::of(&ctx.cfg);
    read_lines(ctx, team).into_iter().filter(|l| !decode_text_in(&l.text, lang).readable && tr[l.id.to_string()].is_null()).collect()
}

/// What `penelope teams translate NAME` would cost: the number of marked lines and a token estimate.
pub fn translate_estimate(ctx: &Ctx, team: &str) -> (usize, u64) {
    let lines = marked_lines(ctx, team);
    let chars: usize = lines.iter().map(|l| l.text.chars().count() + 12).sum();
    (lines.len(), (chars as u64 / 4) * 2 + 120)
}

/// Opt-in: the weaker model reads the marked lines only. Returns how many lines it translated and the cost line.
pub fn translate(ctx: &Ctx, team: &str) -> Result<String, String> {
    let lines = marked_lines(ctx, team);
    if lines.is_empty() {
        return Ok("No marked line. Nothing to translate.".to_string());
    }
    let model = ctx.cfg["weak"].clone();
    if !model["model"].is_string() {
        return Err("NOT translated. No weaker model is set (penelope provider use NAME --role condenser).".to_string());
    }
    let system = "You turn compressed team chat lines into one plain sentence each. Keep names, numbers and paths. Answer ONLY one JSON object that maps the line number to the sentence. No prose, no code fences.";
    let user: String = lines.iter().map(|l| format!("{}: {}", l.id, l.text)).collect::<Vec<_>>().join("\n");
    let before = crate::cost::total_eur(ctx);
    let (answer, used) = crate::weak::ask_usage(&model, system, &user)?;
    crate::cost::record_usage(ctx, "condenser", &used.model_name(model["model"].as_str().unwrap_or("")), &used);
    let (Some(s), Some(e)) = (answer.find('{'), answer.rfind('}')) else { return Err("NOT translated. The model wrote no JSON.".to_string()) };
    let v: Value = serde_json::from_str(&answer[s..=e]).map_err(|e| format!("NOT translated. The model wrote no valid JSON ({}).", e))?;
    let mut tr = translations(ctx, team);
    let mut done = 0;
    for l in &lines {
        if let Some(t) = v[l.id.to_string()].as_str().filter(|t| !t.trim().is_empty()) {
            tr[l.id.to_string()] = json!(crate::privacy::mask(t).0.chars().take(TEXT_MAX * 2).collect::<String>());
            done += 1;
        }
    }
    write_json(&team_dir(ctx, team).join("translations.json"), &tr)?;
    render_all(ctx, team)?;
    Ok(format!("{} of {} marked lines translated. {} tokens in, {} out, {:.4} EUR.", done, lines.len(), used.tokens_in, used.tokens_out, crate::cost::total_eur(ctx) - before))
}

// ---------------------------------------------------------------------------------------------------------------
// Token measurement
// ---------------------------------------------------------------------------------------------------------------

/// A fixed 10-message exchange of two agents that fix a failing test, in compact lines and in plain prose.
pub fn sample_exchange() -> (Vec<Line>, Vec<(String, String)>) {
    let compact = [
        ("alice", "bob", "ask", "test parser::tail fails. you take lexer?"),
        ("bob", "alice", "ans", "yes. lexer.rs only. you parser.rs"),
        ("alice", "bob", "info", "cause: tail token dropped at eof"),
        ("bob", "alice", "info", "lexer ok. 41/41 pass"),
        ("alice", "bob", "ask", "peek at eof. patch parser.rs:88?"),
        ("bob", "alice", "ans", "patch ok. no lexer change needed"),
        ("alice", "bob", "info", "patched. cargo test 42/42"),
        ("bob", "alice", "ask", "clippy clean?"),
        ("alice", "bob", "ans", "clean. 0 warnings"),
        ("bob", "*", "done", "fixed parser.rs:88. tests 42/42"),
    ];
    let prose = [
        ("alice", "Hi Bob, the test parser::tail is failing right now. Could you please take a look at the lexer while I investigate the parser?"),
        ("bob", "Hi Alice, yes, I will take the lexer. I will only touch lexer.rs, so you can work on parser.rs without any conflicts."),
        ("alice", "I found the cause of the failure: the tail token is dropped when the parser reaches the end of the file."),
        ("bob", "I checked the lexer and it is fine. All 41 of the 41 tests in the lexer module pass, so the problem is not on my side."),
        ("alice", "Then I would like to peek at the end of the file before dropping the token. Shall I patch parser.rs at line 88?"),
        ("bob", "Yes, please go ahead with that patch. No change in the lexer is needed for it, as far as I can tell."),
        ("alice", "I have applied the patch to parser.rs. I ran cargo test and now all 42 of the 42 tests pass."),
        ("bob", "That is great news. Did you also run clippy to check that the code is clean and has no new warnings?"),
        ("alice", "Yes, I ran clippy and the code is clean. There are 0 warnings in the output."),
        ("bob", "To summarize for the whole team: I fixed the failing test with a patch at parser.rs line 88, and all 42 of the 42 tests pass."),
    ];
    let lines = compact.iter().enumerate().map(|(i, (f, t, k, x))| Line { id: i as u64 + 1, t: 1_764_590_000 + i as u64 * 30, from: f.to_string(), to: t.to_string(), kind: k.to_string(), text: x.to_string() }).collect();
    (lines, prose.iter().map(|(f, x)| (f.to_string(), x.to_string())).collect())
}

/// Characters and an estimate of tokens (4 characters per token, the estimate `compact::estimate_tokens` uses) of the
/// sample exchange as read by an agent: compact `team_read` lines against plain prose with a name and a colon.
pub fn measure_sample() -> Value {
    let (lines, prose) = sample_exchange();
    let compact: String = lines.iter().map(view_line).collect::<Vec<_>>().join("\n");
    let plain: String = prose.iter().map(|(f, x)| format!("{}: {}", f, x)).collect::<Vec<_>>().join("\n");
    let est = |s: &str| (s.chars().count() as u64).div_ceil(4);
    json!({"messages": lines.len(), "compact_chars": compact.chars().count(), "prose_chars": plain.chars().count(),
           "compact_tokens_est": est(&compact), "prose_tokens_est": est(&plain),
           "ratio": (plain.chars().count() as f64 / compact.chars().count().max(1) as f64 * 100.0).round() / 100.0,
           "compact": compact, "prose": plain})
}

/// The same sample counted by the endpoint of the weaker model: three one-token requests (an empty text, the compact
/// lines, the prose) whose `prompt_tokens` differ only by the text. Costs a few cents at most.
pub fn measure_real(ctx: &Ctx) -> Result<Value, String> {
    let model = ctx.cfg["weak"].clone();
    if !model["model"].is_string() {
        return Err("No weaker model is set.".to_string());
    }
    let m = measure_sample();
    let system = "Answer with the single word OK.";
    let mut used = crate::llm::Usage::default();
    let mut count = |text: &str| crate::weak::ask_usage(&model, system, text).map(|(_, u)| { used.add_usage(&u); u.tokens_in });
    let base = count("x")?;
    let compact = count(m["compact"].as_str().unwrap_or(""))?;
    let prose = count(m["prose"].as_str().unwrap_or(""))?;
    crate::cost::record_usage(ctx, "condenser", model["model"].as_str().unwrap_or(""), &used);
    let (c, p) = (compact.saturating_sub(base) + 1, prose.saturating_sub(base) + 1);
    Ok(json!({"model": model["model"], "messages": 10, "compact_tokens": c, "prose_tokens": p, "ratio": (p as f64 / c as f64 * 100.0).round() / 100.0,
              "compact_chars": m["compact_chars"], "prose_chars": m["prose_chars"]}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(name: &str) -> Ctx {
        let dir = std::env::temp_dir().join(format!("penelope-teams-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        for n in ["alice", "bob", "carol"] {
            crate::agents::save(&ctx, &crate::agents::parse(&format!("${}(role=lead)", n)).unwrap()).unwrap();
        }
        ctx
    }

    #[test]
    fn a_team_needs_two_stored_agents_and_keeps_its_rules() {
        let ctx = ctx("create");
        assert!(create(&ctx, "Bad Name", &["alice".into(), "bob".into()], "person").unwrap_err().contains("lower case"));
        assert!(create(&ctx, "t", &["alice".into()], "person").unwrap_err().contains("at least two"));
        assert!(create(&ctx, "t", &["alice".into(), "alice".into()], "person").unwrap_err().contains("at least two"));
        assert!(create(&ctx, "t", &["alice".into(), "nobody".into()], "person").unwrap_err().contains("No stored agent"));
        let t = create(&ctx, "duo", &["alice".into(), "$bob".into()], "person").unwrap();
        assert_eq!(t["members"], json!(["alice", "bob"]));
        assert_eq!(t["created_by"], "person");
        assert!(t["created_at"].as_u64().unwrap() > 1_700_000_000);
        assert!(create(&ctx, "duo", &["alice".into(), "bob".into()], "person").unwrap_err().contains("exists"));
        add_member(&ctx, "duo", "carol").unwrap();
        assert!(add_member(&ctx, "duo", "carol").unwrap_err().contains("already"));
        assert_eq!(teams_of(&ctx, "carol"), vec!["duo".to_string()]);
        remove_member(&ctx, "duo", "carol").unwrap();
        assert!(remove_member(&ctx, "duo", "bob").unwrap_err().contains("at least two"));
        crate::agents::set_archived(&ctx, "carol", true).unwrap();
        assert!(add_member(&ctx, "duo", "carol").unwrap_err().contains("archived"));
        assert_eq!(list_json(&ctx)["teams"][0]["name"], "duo");
        assert!(show_json(&ctx, "duo").unwrap()["chat_md"].as_str().unwrap().ends_with("chat.md"));
        delete(&ctx, "duo").unwrap();
        assert!(!exists(&ctx, "duo") && !team_dir(&ctx, "duo").exists());
        assert!(delete(&ctx, "duo").is_err());
    }

    #[test]
    fn a_line_round_trips_and_escapes_the_separator() {
        let l = Line { id: 7, t: 1_764_590_000, from: "alice".into(), to: "*".into(), kind: "info".into(), text: "a|b \\ c".into() };
        let raw = format_line(&l);
        assert_eq!(raw, "KRK:1|M:7|T:1764590000|F:alice|R:*|K:info|X:a\\|b \\\\ c");
        assert_eq!(parse_line(&raw).unwrap(), l);
        assert_eq!(view_line(&l), "alice info *: a|b \\ c");
        assert_eq!(view_line(&Line { to: "bob".into(), ..l.clone() }), "alice info: a|b \\ c");
        assert!(parse_line("KRK:2|M:1|T:1|F:a|R:b|K:ask|X:x").is_err());
        assert!(parse_line("KRK:1|M:1|T:1|F:a|R:b|K:shout|X:x").unwrap_err().contains("unknown kind"));
        assert!(parse_line("KRK:1|M:1|T:1|F:a|R:b|K:ask").unwrap_err().contains("missing field X"));
    }

    #[test]
    fn posting_appends_under_a_lock_and_checks_who_may_speak() {
        let ctx = ctx("post");
        create(&ctx, "duo", &["alice".into(), "bob".into()], "person").unwrap();
        assert_eq!(post(&ctx, "duo", "alice", "bob", "ask", "run the tests first?").unwrap(), 1);
        assert_eq!(post(&ctx, "duo", "bob", "*", "ans", "yes   please\nnow").unwrap(), 2);
        assert!(post(&ctx, "duo", "carol", "bob", "info", "x").unwrap_err().contains("not in team"));
        assert!(post(&ctx, "duo", "alice", "carol", "info", "x").unwrap_err().contains("not in team"));
        assert!(post(&ctx, "duo", "alice", "alice", "info", "x").unwrap_err().contains("yourself"));
        assert!(post(&ctx, "duo", "alice", "bob", "shout", "x").unwrap_err().contains("kind is one of"));
        assert!(post(&ctx, "duo", "alice", "bob", "info", &"x".repeat(301)).unwrap_err().contains("at most 300"));
        assert!(post(&ctx, "duo", "alice", "bob", "info", "  ").unwrap_err().contains("empty"));
        assert_eq!(post(&ctx, "duo", "session-0a1b2c3d", "*", "ask", "status?").unwrap(), 3);
        let lines = read_lines(&ctx, "duo");
        assert_eq!(lines.iter().map(|l| l.id).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(lines[1].text, "yes please now", "whitespace is collapsed");
        let raw = fs::read_to_string(chat_path(&ctx, "duo")).unwrap();
        assert_eq!(raw.lines().count(), 3);
        assert!(raw.lines().all(|l| l.starts_with("KRK:1|M:")));
        // two threads write at once: every line lands once, ids are unique
        let c2 = ctx.clone();
        let hs: Vec<_> = (0..2).map(|k| { let c = c2.clone(); std::thread::spawn(move || for i in 0..10 { post(&c, "duo", if k == 0 { "alice" } else { "bob" }, "*", "info", &format!("t{} m{}", k, i)).unwrap(); }) }).collect();
        for h in hs { h.join().unwrap(); }
        let ids: Vec<u64> = read_lines(&ctx, "duo").iter().map(|l| l.id).collect();
        assert_eq!(ids, (1..=23).collect::<Vec<u64>>());
    }

    #[test]
    fn a_reader_gets_only_lines_for_it_since_its_last_read() {
        let ctx = ctx("read");
        create(&ctx, "trio", &["alice".into(), "bob".into(), "carol".into()], "person").unwrap();
        post(&ctx, "trio", "alice", "bob", "ask", "for bob").unwrap();
        post(&ctx, "trio", "alice", "carol", "ask", "for carol").unwrap();
        post(&ctx, "trio", "alice", "*", "info", "for all").unwrap();
        post(&ctx, "trio", "bob", "*", "info", "bob says").unwrap();
        let b = read_for(&ctx, "trio", "bob", 10).unwrap();
        assert_eq!(b.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), vec!["for bob", "for all"], "no own line, none for carol");
        assert!(read_for(&ctx, "trio", "bob", 10).unwrap().is_empty(), "the cursor moved");
        assert_eq!(unread_for(&ctx, "trio", "carol"), 3);
        let c = read_for(&ctx, "trio", "carol", 2).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(unread_for(&ctx, "trio", "carol"), 1, "the rest stays unread");
        assert_eq!(read_for(&ctx, "trio", "carol", 2).unwrap()[0].text, "bob says");
        post(&ctx, "trio", "bob", "alice", "ans", "later").unwrap();
        assert_eq!(read_for(&ctx, "trio", "carol", 5).unwrap().len(), 0);
        assert_eq!(read_for(&ctx, "trio", "alice", 5).unwrap().iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), vec!["bob says", "later"]);
    }

    #[test]
    fn the_decoder_restores_spaces_dots_camel_case_and_abbreviations() {
        let d = decode_text("fix.parser.tests.pass");
        assert_eq!((d.text.as_str(), d.readable), ("Fix parser tests pass.", true));
        assert_eq!(decode_text("readTheFileAndFixIt").text, "Read The File And Fix It.");
        assert_eq!(decode_text("ihavefixedtheparser").text, "I have fixed the parser.");
        assert_eq!(decode_text("the.tests.are.green.now").text, "The tests are green now.");
        assert_eq!(decode_text("pls chk the cfg in src/main.rs and lgtm").text, "please check the configuration in src/main.rs and looks good to me");
        // file names, versions, paths and plain words stay as they are
        for same in ["edit core/src/agents.rs line 88", "main.rs and Cargo.toml", "version 1.2.3 is out", "see https://example.com/a.b.c", "all 42 tests pass"] {
            let d = decode_text(same);
            assert!(d.readable && d.changes.is_empty() && d.text == same, "{} -> {:?}", same, d);
        }
        // a code with no words in it is marked and keeps its raw text
        for code in ["t7x9q2k8m4zz", "Zm9vYmFyYmF6cXV4MTIzNDU2Nzg5MGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ", "qzxwvkjhgfdsazxcvb"] {
            let d = decode_text(code);
            assert!(!d.readable && d.text == code, "{} -> {:?}", code, d);
        }
        assert_eq!(decode_text("xqzvkw"), Decoded { text: "xqzvkw".into(), readable: true, changes: vec![] }, "a short word is left as it is");
        assert!(!decode_text("").readable);
    }

    #[test]
    fn chat_md_is_written_after_every_append_and_marks_what_it_cannot_read() {
        let mut ctx = ctx("md");
        ctx.cfg["language"] = json!("de");
        create(&ctx, "duo", &["alice".into(), "bob".into()], "person").unwrap();
        post(&ctx, "duo", "alice", "bob", "ask", "fix.parser.tests.pass").unwrap();
        let md = fs::read_to_string(readable_path(&ctx, "duo")).unwrap();
        assert!(md.contains("# Team-Chat duo") && md.contains("alice → bob · Frage · Fix parser tests pass."), "{}", md);
        post(&ctx, "duo", "bob", "*", "block", "t7x9q2k8m4zz").unwrap();
        let md = fs::read_to_string(readable_path(&ctx, "duo")).unwrap();
        assert!(md.contains("bob → alle · Blockiert · ⚠ nicht lesbar, Rohtext: `t7x9q2k8m4zz`"), "{}", md);
        assert_eq!(md, render_all(&ctx, "duo").unwrap(), "the appended view equals the full rebuild");
        assert_eq!(marked_lines(&ctx, "duo").len(), 1);
        let (n, tokens) = translate_estimate(&ctx, "duo");
        assert_eq!(n, 1);
        assert!(tokens > 100 && tokens < 400, "{}", tokens);
        // a stored translation replaces the mark
        write_json(&team_dir(&ctx, "duo").join("translations.json"), &json!({"2": "the build is blocked"})).unwrap();
        let md = render_all(&ctx, "duo").unwrap();
        assert!(md.contains("the build is blocked *(übersetzt)*") && !md.contains("⚠ nicht lesbar"), "{}", md);
        assert!(marked_lines(&ctx, "duo").is_empty());
    }

    #[test]
    fn chat_md_and_the_decoder_speak_english_german_and_spanish() {
        // kind words, "everyone", the mark of an unreadable line and the translation note, per language
        let want = [
            ("en", "# Team chat duo", "alice → bob · Question · Fix parser tests pass.", "bob → all · Blocked · ⚠ unreadable, raw text: `t7x9q2k8m4zz`", "*(translated)*"),
            ("de", "# Team-Chat duo", "alice → bob · Frage · Fix parser tests pass.", "bob → alle · Blockiert · ⚠ nicht lesbar, Rohtext: `t7x9q2k8m4zz`", "*(übersetzt)*"),
            ("es", "# Chat del equipo duo", "alice → bob · Pregunta · Fix parser tests pass.", "bob → todos · Bloqueado · ⚠ ilegible, texto original: `t7x9q2k8m4zz`", "*(traducido)*"),
        ];
        for (code, head, first, second, translated) in want {
            let mut ctx = ctx(&format!("lang-{}", code));
            ctx.cfg["language"] = json!(code);
            create(&ctx, "duo", &["alice".into(), "bob".into()], "person").unwrap();
            post(&ctx, "duo", "alice", "bob", "ask", "fix.parser.tests.pass").unwrap();
            post(&ctx, "duo", "bob", "*", "block", "t7x9q2k8m4zz").unwrap();
            let md = fs::read_to_string(readable_path(&ctx, "duo")).unwrap();
            assert!(md.contains(head) && md.contains(first) && md.contains(second), "{}: {}", code, md);
            assert_eq!(md, render_all(&ctx, "duo").unwrap(), "{}: the appended view equals the full rebuild", code);
            write_json(&team_dir(&ctx, "duo").join("translations.json"), &json!({"2": "x"})).unwrap();
            assert!(render_all(&ctx, "duo").unwrap().contains(translated), "{}", code);
        }
        assert_eq!(kind_word("done", Lang::En), "Done");
        assert_eq!(kind_word("done", Lang::Es), "Hecho");
        assert_eq!(kind_word("ans", Lang::De), "Antwort");
        assert_eq!(kind_word("info", Lang::Es), "Info");
    }

    #[test]
    fn abbreviations_expand_in_the_language_of_the_chat() {
        let line = "pls chk the cfg in src/main.rs and lgtm";
        assert_eq!(decode_text_in(line, Lang::En).text, "please check the configuration in src/main.rs and looks good to me");
        assert_eq!(decode_text_in(line, Lang::De).text, "bitte prüfen the Konfiguration in src/main.rs and sieht gut aus");
        assert_eq!(decode_text_in(line, Lang::Es).text, "por favor comprobar the configuración in src/main.rs and se ve bien");
        assert!(decode_text_in("rdy wip", Lang::De).changes.contains(&"abbreviations"));
        // a run of German or Spanish words without spaces is cut into words only in that language
        let de = decode_text_in("ichhabedenparserrepariert", Lang::De);
        assert_eq!((de.text.as_str(), de.readable), ("Ich habe den parser repariert.", true));
        let es = decode_text_in("hearregladoelparser", Lang::Es);
        assert_eq!((es.text.as_str(), es.readable), ("He arreglado el parser.", true));
        assert!(!decode_text_in("ichhabedenparserrepariert", Lang::En).readable, "English has no German words");
        // both tables list the same short forms in the same order
        assert!(ABBREVIATIONS.iter().zip(ABBREVIATIONS_DE).zip(ABBREVIATIONS_ES).all(|((a, b), c)| a.0 == b.0 && a.0 == c.0) && ABBREVIATIONS.len() == ABBREVIATIONS_DE.len() && ABBREVIATIONS.len() == ABBREVIATIONS_ES.len());
    }

    #[test]
    fn a_session_label_is_short_and_stable() {
        let mut ctx = ctx("label");
        ctx.cfg["_session"] = json!("api-18a2b3c4d5e6f7-1234");
        let a = session_label(&ctx);
        assert!(a.starts_with("session-") && a.len() == 16, "{}", a);
        assert_eq!(a, label_of("api-18a2b3c4d5e6f7-1234"));
        assert_ne!(a, label_of("api-18a2b3c4d5e6f7-1235"));
    }

    #[test]
    fn the_compact_form_costs_a_fraction_of_prose() {
        let m = measure_sample();
        assert_eq!(m["messages"], 10);
        let (c, p) = (m["compact_tokens_est"].as_u64().unwrap(), m["prose_tokens_est"].as_u64().unwrap());
        assert!(c * 2 < p, "compact {} tokens, prose {}", c, p);
    }

    #[test]
    fn an_answer_or_info_to_everyone_wakes_nobody_but_a_question_and_the_person_do() {
        let ctx = ctx("wakes");
        create(&ctx, "w3", &["alice".into(), "bob".into(), "carol".into()], "person").unwrap();
        post(&ctx, "w3", "alice", "*", "ans", "antwort").unwrap();
        post(&ctx, "w3", "alice", "*", "info", "info").unwrap();
        assert_eq!((unread_for(&ctx, "w3", "bob"), wake_count_for(&ctx, "w3", "bob")), (2, 0), "read, but no wake");
        post(&ctx, "w3", "alice", "*", "ask", "frage").unwrap();
        post(&ctx, "w3", "alice", "carol", "ans", "direkt").unwrap();
        assert_eq!(wake_count_for(&ctx, "w3", "bob"), 1, "the ask to * wakes");
        assert_eq!(wake_count_for(&ctx, "w3", "carol"), 2, "ask to * and ans to carol");
        post(&ctx, "w3", "session-cli", "*", "info", "fyi der Person").unwrap();
        assert_eq!(wake_count_for(&ctx, "w3", "bob"), 2, "a line of the person always wakes");
    }

    #[test]
    fn an_answer_is_a_chat_message_without_the_own_name_and_keeps_its_line_breaks() {
        let ctx = ctx("answer");
        crate::agents::save(&ctx, &crate::agents::parse("$code-guardian(role=lead)").unwrap()).unwrap();
        create(&ctx, "wa", &["code-guardian".into(), "bob".into()], "person").unwrap();
        for said in ["code-guardian: Mir geht es gut.", "**Code Guardian:** Mir geht es gut.", "$code-guardian : Mir geht es gut.", "Mir geht es gut."] {
            let id = post_answer(&ctx, "wa", "code-guardian", "*", said).unwrap().unwrap();
            let l = read_lines(&ctx, "wa").into_iter().find(|l| l.id == id).unwrap();
            assert_eq!((l.kind.as_str(), l.text.as_str()), ("ans", "Mir geht es gut."), "{}", said);
        }
        post(&ctx, "wa", "code-guardian", "bob", "ask", "code-guardian: which file?").unwrap();
        assert_eq!(read_lines(&ctx, "wa").last().unwrap().text, "which file?", "the same for team_post");
        // another colon is text
        post_answer(&ctx, "wa", "bob", "*", "Zwei Punkte:\n\n\n- a|b\n- c").unwrap();
        let l = read_lines(&ctx, "wa").pop().unwrap();
        assert_eq!(l.text, "Zwei Punkte:\n\n- a|b\n- c");
        assert_eq!(view_line(&l), "bob ans *: Zwei Punkte: - a|b - c", "a reader pays for one line");
        assert!(fs::read_to_string(readable_path(&ctx, "wa")).unwrap().contains("Zwei Punkte: - a|b - c"));
        // nothing to add is no message
        for empty in ["-", " – ", ""] {
            assert_eq!(post_answer(&ctx, "wa", "bob", "*", empty).unwrap(), None);
        }
        // a long answer is cut at a sentence, the reader gets less of it
        let long = "Das ist ein Satz mit einigen Worten. ".repeat(60);
        post_answer(&ctx, "wa", "bob", "*", &long).unwrap();
        let l = read_lines(&ctx, "wa").pop().unwrap();
        assert!(l.text.chars().count() <= ANSWER_MAX && l.text.ends_with("Worten. …"), "{}", l.text);
        assert!(view_line(&l).chars().count() <= TEXT_MAX + 20);
    }

    /// The stored chat of 16.12.2026 with a status line after the answer.
    #[test]
    fn the_reading_view_leaves_out_the_status_line_after_an_answer_and_keeps_a_result() {
        let l = |id: u64, from: &str, kind: &str, text: &str| Line { id, t: 1, from: from.into(), to: "*".into(), kind: kind.into(), text: text.into() };
        let old = [
            l(1, "session-ea90e208", "ask", "Hallo wie geht es euch"),
            l(2, "code-guardian", "ans", "code-guardian: Mir geht es gut, bereit."),
            l(3, "code-guardian", "done", "code-guardian: Begrüßung beantwortet, keine weitere Aufgabe."),
            l(4, "bob", "ans", "Tests laufen."),
            l(5, "bob", "done", "42 grün, src/x.rs"),
            l(6, "alice", "done", "Fertig."),
        ];
        let seen: Vec<(u64, String)> = chat_view(&old).into_iter().map(|l| (l.id, l.text)).collect();
        assert_eq!(seen.iter().map(|s| s.0).collect::<Vec<_>>(), vec![1, 2, 4, 5, 6]);
        assert_eq!(seen[1].1, "Mir geht es gut, bereit.");
    }

    #[test]
    fn a_message_of_the_person_may_be_long_and_reaches_the_members_whole() {
        let ctx = ctx("person");
        create(&ctx, "pm", &["alice".into(), "bob".into()], "person").unwrap();
        let long = format!("Bitte prüft das:\n{}Ende", "Ein Satz mit Worten. ".repeat(60));
        post_person(&ctx, "pm", "session-cli", "*", "ask", &long).unwrap();
        let l = read_lines(&ctx, "pm").pop().unwrap();
        assert!(l.text.starts_with("Bitte prüft das:\nEin Satz") && l.text.ends_with("Ende"), "{}", l.text);
        assert!(view_line(&l).ends_with("Ende"), "no member reads half of it");
        assert!(post_person(&ctx, "pm", "session-cli", "*", "ask", &"x".repeat(PERSON_MAX + 1)).unwrap_err().contains("at most 4000"));
        assert!(post_person(&ctx, "pm", "session-cli", "*", "ask", " \n ").unwrap_err().contains("empty"));
        assert!(post(&ctx, "pm", "session-cli", "*", "ask", &long).is_err(), "the tool of a model keeps its limit");
    }

    #[test]
    fn a_post_without_kind_is_info_to_a_member_and_ask_to_everyone() {
        assert_eq!(default_kind("bob", ""), "info");
        assert_eq!(default_kind("*", ""), "ask", "a line to everyone without kind wakes");
        assert_eq!(default_kind("*", "ans"), "ans", "an explicit ans to * stays quiet");
        assert_eq!(default_kind("*", "info"), "info", "an explicit info to * stays quiet");
        assert_eq!(default_kind("bob", "block"), "block");
    }
}
