//! The whiteboard: short-term memory that the clusters, parts and sessions of one project share.
//!
//! The spec is `docs/WHITEBOARD.md`. An entry is one short item: a decision, a fact, a question, a reference or a
//! warning, at most 400 characters after the privacy filter. The board is one append-only file,
//! `.penelope/board/board.jsonl`, with one event per line: `write`, `read`, `pin`, `resolve` and `evict`. Every change
//! reads the file under `board.lock`, adds its lines and writes the whole file through a temporary file and a rename
//! (`fslock::write_atomic`), so a killed writer leaves the old file and two processes lose nothing.
//!
//! A part sees only an index of at most `board.prompt_lines` lines (pinned first, then the newest) and opens the
//! entries it needs with `board_read`, five at most. A read counts once per distinct reader, and the author does not
//! count as a reader of its own entry.
//!
//! At `board.max_entries` the oldest unpinned entry that nobody read leaves the board first. Then the oldest unpinned
//! entry that was read, then the oldest pinned one.
//!
//! After `board.ttl_hours` the board is consolidated without a model: pinned entries, decisions and facts that two
//! readers opened, and open questions become notes of the project memory with their refs. Everything else is dropped.
//! The board file is archived as `board-DATE.jsonl.gz`, archives older than 7 days are deleted, and the board starts
//! empty.

use crate::config::Ctx;
use crate::memory::Memory;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const KINDS: [&str; 5] = ["decision", "fact", "question", "ref", "warning"];
/// The longest text of one entry, counted in characters.
pub const MAX_TEXT: usize = 400;
/// The most entries one `board_read` returns.
pub const MAX_READ: usize = 5;
/// The most `ref` entries a lookup in the long-term memory writes.
pub const MAX_LOOKUP_REFS: usize = 5;
const MAX_REFS: usize = 8;
const MAX_REF_LEN: usize = 200;
const PREVIEW_CHARS: usize = 60;
const AUTHOR_CHARS: usize = 16;
/// Readers a decision or a fact needs to survive a consolidation.
const KEEP_READERS: usize = 2;
const ARCHIVE_DAYS: i64 = 7;
const DEFAULT_TTL_HOURS: i64 = 72;
const DEFAULT_MAX_ENTRIES: u64 = 200;
const DEFAULT_PROMPT_LINES: u64 = 12;

/// The settings `board.*` after clamping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub ttl_hours: u64,
    pub max_entries: usize,
    pub prompt_lines: usize,
}

/// `board.ttl_hours` stays between 24 and 168 hours.
pub fn clamp_ttl(hours: i64) -> u64 {
    hours.clamp(24, 168) as u64
}

pub fn settings(ctx: &Ctx) -> Settings {
    let b = &ctx.cfg["board"];
    let ttl = b["ttl_hours"].as_i64().or_else(|| b["ttl_hours"].as_f64().map(|f| f as i64)).unwrap_or(DEFAULT_TTL_HOURS);
    Settings {
        enabled: b["enabled"].as_bool().unwrap_or(true),
        ttl_hours: clamp_ttl(ttl),
        max_entries: b["max_entries"].as_u64().unwrap_or(DEFAULT_MAX_ENTRIES).clamp(1, 5000) as usize,
        prompt_lines: b["prompt_lines"].as_u64().unwrap_or(DEFAULT_PROMPT_LINES).min(50) as usize,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: String,
    pub kind: String,
    pub text: String,
    pub refs: Vec<String>,
    /// `CLUSTER/PART`, a cluster id, or `session`.
    pub author: String,
    /// Origin level 0 to 3, as in `memory.log`. A person's entry (3) never leaves this machine.
    pub level: u8,
    pub t: u64,
    /// The distinct readers, never the author.
    pub readers: Vec<String>,
    pub pinned: bool,
    pub resolved: bool,
    pub evicted: bool,
}

impl Entry {
    pub fn reads(&self) -> usize {
        self.readers.len()
    }

    /// The cluster id or `session`: the group an entry gets in the long-term memory.
    pub fn group(&self) -> String {
        let head = self.author.split('/').next().unwrap_or("session");
        let clean: String = head.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' }).collect();
        if clean.is_empty() { "session".to_string() } else { clean }
    }
}

/// The entries of the file in the order they were written, plus the numbers the next write needs.
#[derive(Default)]
struct State {
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
    /// Write events in the file, evicted ones included: the `n` of the next id.
    writes: usize,
}

impl State {
    fn apply(&mut self, ev: &Value) {
        let id = ev["id"].as_str().unwrap_or("");
        match ev["e"].as_str().unwrap_or("") {
            "write" => {
                self.writes += 1;
                if id.is_empty() || self.index.contains_key(id) {
                    return;
                }
                self.index.insert(id.to_string(), self.entries.len());
                self.entries.push(Entry {
                    id: id.to_string(),
                    kind: ev["kind"].as_str().unwrap_or("fact").to_string(),
                    text: ev["text"].as_str().unwrap_or("").to_string(),
                    refs: ev["refs"].as_array().map(|a| a.iter().filter_map(|r| r.as_str().map(String::from)).collect()).unwrap_or_default(),
                    author: ev["author"].as_str().unwrap_or("session").to_string(),
                    level: ev["level"].as_u64().unwrap_or(1).min(3) as u8,
                    t: ev["t"].as_u64().unwrap_or(0),
                    readers: Vec::new(),
                    pinned: false,
                    resolved: false,
                    evicted: false,
                });
            }
            other => {
                let Some(&at) = self.index.get(id) else { return };
                let e = &mut self.entries[at];
                match other {
                    "read" => {
                        let by = ev["by"].as_str().unwrap_or("").to_string();
                        if !by.is_empty() && by != e.author && !e.readers.contains(&by) {
                            e.readers.push(by);
                        }
                    }
                    "pin" => e.pinned = true,
                    "resolve" => e.resolved = true,
                    "evict" => e.evicted = true,
                    _ => {}
                }
            }
        }
    }

    fn get(&self, id: &str) -> Option<&Entry> {
        self.index.get(id).map(|&i| &self.entries[i]).filter(|e| !e.evicted)
    }

    /// Entries that are on the board: not evicted. A resolved entry stays until the consolidation.
    fn live(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| !e.evicted)
    }

    /// Entries that are open: live and not resolved. The index and a search show only these.
    fn open(&self) -> impl Iterator<Item = &Entry> {
        self.live().filter(|e| !e.resolved)
    }

    fn first_t(&self) -> Option<u64> {
        self.entries.iter().map(|e| e.t).min()
    }
}

fn parse(text: &str) -> State {
    let mut state = State::default();
    for line in text.lines() {
        if let Ok(ev) = serde_json::from_str::<Value>(line) {
            state.apply(&ev);
        }
    }
    state
}

pub fn dir(ctx: &Ctx) -> PathBuf {
    ctx.root.join("board")
}

fn file(ctx: &Ctx) -> PathBuf {
    dir(ctx).join("board.jsonl")
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The file text. Bytes that are not UTF-8 become replacement characters, so one bad byte hides no other line.
fn read_text(path: &Path) -> String {
    fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

fn load(ctx: &Ctx) -> State {
    parse(&read_text(&file(ctx)))
}

/// One locked change: the events a closure adds are applied to the state at once and written together.
struct Tx {
    state: State,
    events: Vec<Value>,
}

impl Tx {
    fn push(&mut self, ev: Value) {
        self.state.apply(&ev);
        self.events.push(ev);
    }
}

/// Runs `f` under `board.lock` on the current file and writes the lines it pushed through a temporary file and a rename.
fn mutate<T>(ctx: &Ctx, f: impl FnOnce(&mut Tx) -> Result<T, String>) -> Result<T, String> {
    let folder = dir(ctx);
    fs::create_dir_all(&folder).map_err(|e| format!("cannot create {}: {}", folder.display(), e))?;
    crate::fslock::sweep(&folder);
    let _lock = crate::fslock::Lock::take(&folder, "board.lock")?;
    let path = file(ctx);
    let mut body = read_text(&path);
    let mut tx = Tx { state: parse(&body), events: Vec::new() };
    let out = f(&mut tx)?;
    if !tx.events.is_empty() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n'); // a half-written last line stays a line of its own
        }
        for ev in &tx.events {
            body.push_str(&ev.to_string());
            body.push('\n');
        }
        crate::fslock::write_atomic(&path, body.as_bytes()).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    }
    Ok(out)
}

fn off_error(ctx: &Ctx) -> Option<String> {
    (!settings(ctx).enabled).then(|| "NOT done. The whiteboard is off (board.enabled is false).".to_string())
}

/// Who acts: `CLUSTER/PART` inside a cluster, the cluster id when no part is known, else `session`.
pub fn actor() -> String {
    match crate::clusters::current_cluster() {
        Some(c) => match crate::clusters::current_part() {
            Some(p) => format!("{}/{}", c, p),
            None => c,
        },
        None => "session".to_string(),
    }
}

/// The origin level of a new entry: 0 while the session holds outside text (a tainted session), else the level of the
/// running part (1 in a cluster, 3 for a person).
fn writer_level() -> u8 {
    if crate::gates::active().is_some() { 0 } else { crate::clusters::current_level() }
}

fn chars_of(text: &str) -> usize {
    text.chars().count()
}

fn too_long(n: usize) -> String {
    format!("NOT written. The text has {} characters, the limit is {}. Split it into entries of one fact each, or write the detail to a file and put its path in refs.", n, MAX_TEXT)
}

/// Adds one entry. Returns the entry and the id of the entry that left the board to make room, if any.
pub fn write_as(ctx: &Ctx, kind: &str, text: &str, refs: &[String], author: &str, level: u8, at: u64) -> Result<(Entry, Option<String>, usize), String> {
    if let Some(e) = off_error(ctx) {
        return Err(e);
    }
    let kind = kind.trim().to_lowercase();
    if !KINDS.contains(&kind.as_str()) {
        return Err(format!("NOT written. kind must be one of: {}.", KINDS.join(", ")));
    }
    let raw = text.trim();
    if raw.is_empty() {
        return Err("NOT written. The text is empty.".to_string());
    }
    if chars_of(raw) > MAX_TEXT {
        return Err(too_long(chars_of(raw)));
    }
    let (masked, mut hits) = crate::tools::guard_count(ctx, raw);
    let masked = masked.split_whitespace().collect::<Vec<_>>().join(" ");
    if chars_of(&masked) > MAX_TEXT {
        return Err(too_long(chars_of(&masked)));
    }
    let mut clean_refs: Vec<String> = Vec::new();
    for r in refs.iter().map(|r| r.trim()).filter(|r| !r.is_empty()) {
        if chars_of(r) > MAX_REF_LEN {
            return Err(format!("NOT written. A ref has {} characters, the limit is {}.", chars_of(r), MAX_REF_LEN));
        }
        let (m, n) = crate::tools::guard_count(ctx, r);
        hits += n;
        if !clean_refs.contains(&m) {
            clean_refs.push(m);
        }
    }
    if clean_refs.len() > MAX_REFS {
        return Err(format!("NOT written. {} refs, the limit is {}.", clean_refs.len(), MAX_REFS));
    }
    let cap = settings(ctx).max_entries;
    mutate(ctx, |tx| {
        let id = format!("b-{}-{}", at, tx.state.writes + 1);
        tx.push(json!({"e": "write", "id": id, "kind": kind, "text": masked, "refs": clean_refs, "author": author, "level": level.min(3), "t": at}));
        let mut evicted = None;
        while tx.state.live().count() > cap {
            let Some(victim) = pick_victim(&tx.state, &id) else { break };
            tx.push(json!({"e": "evict", "id": victim, "t": at}));
            evicted.get_or_insert(victim);
        }
        let entry = tx.state.get(&id).cloned().ok_or_else(|| "NOT written. The board dropped the entry.".to_string())?;
        Ok((entry, evicted, hits))
    })
}

/// The entry that leaves a full board: the oldest unpinned entry that was never read, then the oldest unpinned entry,
/// then the oldest pinned one. The entry just written never leaves.
fn pick_victim(state: &State, keep: &str) -> Option<String> {
    state.entries.iter().enumerate()
        .filter(|(_, e)| !e.evicted && e.id != keep)
        .min_by_key(|(i, e)| (if e.pinned { 2 } else if e.reads() == 0 { 0 } else { 1 }, *i))
        .map(|(_, e)| e.id.clone())
}

/// Adds one entry as the running part.
pub fn write(ctx: &Ctx, kind: &str, text: &str, refs: &[String]) -> Result<(Entry, Option<String>, usize), String> {
    write_as(ctx, kind, text, refs, &actor(), writer_level(), now())
}

/// What `board_read` looks for. Without ids and without a query the kind alone selects.
#[derive(Clone, Debug, Default)]
pub struct Query {
    pub ids: Vec<String>,
    pub query: String,
    pub kind: String,
}

fn query_words(q: &str) -> Vec<String> {
    q.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '/' && c != '.' && c != '-').map(|w| w.to_lowercase()).filter(|w| w.chars().count() > 1).collect()
}

fn score(e: &Entry, words: &[String]) -> usize {
    let hay = format!("{} {} {} {}", e.text, e.refs.join(" "), e.author, e.kind).to_lowercase();
    words.iter().filter(|w| hay.contains(w.as_str())).count()
}

/// Returns at most five entries and counts one read per distinct reader for each. Unknown ids come back as a second list.
pub fn read_as(ctx: &Ctx, q: &Query, reader: &str, at: u64) -> Result<(Vec<Entry>, Vec<String>), String> {
    if let Some(e) = off_error(ctx) {
        return Err(e);
    }
    let kind = q.kind.trim().to_lowercase();
    if !kind.is_empty() && !KINDS.contains(&kind.as_str()) {
        return Err(format!("NOT read. kind must be one of: {}.", KINDS.join(", ")));
    }
    let words = query_words(&q.query);
    if q.ids.is_empty() && words.is_empty() && kind.is_empty() {
        return Err("NOT read. Give ids, a query or a kind.".to_string());
    }
    mutate(ctx, |tx| {
        let mut picked: Vec<String> = Vec::new();
        let mut unknown: Vec<String> = Vec::new();
        if !q.ids.is_empty() {
            for id in q.ids.iter().map(|i| i.trim()).filter(|i| !i.is_empty()) {
                if picked.len() >= MAX_READ {
                    break;
                }
                match tx.state.get(id) {
                    Some(e) => if !picked.contains(&e.id) { picked.push(e.id.clone()) },
                    None => unknown.push(id.to_string()),
                }
            }
        } else {
            let mut found: Vec<(usize, usize, &Entry)> = tx.state.open().enumerate()
                .filter(|(_, e)| kind.is_empty() || e.kind == kind)
                .map(|(i, e)| (if words.is_empty() { 0 } else { score(e, &words) }, i, e))
                .filter(|(s, _, _)| words.is_empty() || *s > 0)
                .collect();
            // The best match first, then pinned, then the newest.
            found.sort_by(|a, b| b.0.cmp(&a.0).then(b.2.pinned.cmp(&a.2.pinned)).then(b.1.cmp(&a.1)));
            picked = found.into_iter().take(MAX_READ).map(|(_, _, e)| e.id.clone()).collect();
        }
        for id in &picked {
            let new_reader = tx.state.get(id).map(|e| e.author != reader && !e.readers.iter().any(|r| r == reader)).unwrap_or(false);
            if new_reader && !reader.is_empty() {
                tx.push(json!({"e": "read", "id": id, "by": reader, "t": at}));
            }
        }
        let entries = picked.iter().filter_map(|id| tx.state.get(id).cloned()).collect();
        Ok((entries, unknown))
    })
}

pub fn read(ctx: &Ctx, q: &Query) -> Result<(Vec<Entry>, Vec<String>), String> {
    read_as(ctx, q, &actor(), now())
}

fn mark(ctx: &Ctx, id: &str, event: &str, by: &str, at: u64, allowed: &[&str]) -> Result<Entry, String> {
    if let Some(e) = off_error(ctx) {
        return Err(e);
    }
    let id = id.trim();
    mutate(ctx, |tx| {
        let Some(e) = tx.state.get(id) else {
            return Err(format!("NOT done. No entry {} on the board.", id));
        };
        if !allowed.is_empty() && !allowed.contains(&e.kind.as_str()) {
            return Err(format!("NOT done. {} works on {} entries, {} is a {}.", event, allowed.join(" and "), id, e.kind));
        }
        let id = e.id.clone();
        tx.push(json!({"e": event, "id": id, "by": by, "t": at}));
        tx.state.get(&id).cloned().ok_or_else(|| "NOT done. The entry is gone.".to_string())
    })
}

/// Marks an entry as worth keeping: it moves to the long-term memory at the next consolidation.
pub fn pin_as(ctx: &Ctx, id: &str, by: &str, at: u64) -> Result<Entry, String> {
    mark(ctx, id, "pin", by, at, &[])
}

/// Closes a question or replaces a decision. The entry stays in the log and leaves the index.
pub fn resolve_as(ctx: &Ctx, id: &str, by: &str, at: u64) -> Result<Entry, String> {
    mark(ctx, id, "resolve", by, at, &["question", "decision"])
}

fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if chars_of(&flat) <= max {
        return flat;
    }
    let mut cut: String = flat.chars().take(max).collect();
    cut.push('…');
    cut
}

/// The index line of one entry: id, kind, the first 60 characters and the author, about 20 tokens. A star marks a
/// pinned entry.
pub fn index_line(e: &Entry) -> String {
    let who = e.author.rsplit('/').next().unwrap_or(&e.author);
    format!("{}{} {} {} @{}", if e.pinned { "*" } else { "" }, e.id, e.kind, one_line(&e.text, PREVIEW_CHARS), who.chars().take(AUTHOR_CHARS).collect::<String>())
}

/// The open entries, pinned first, then the newest first.
fn ordered(state: &State) -> Vec<&Entry> {
    let mut all: Vec<(usize, &Entry)> = state.entries.iter().enumerate().filter(|(_, e)| !e.evicted && !e.resolved).collect();
    all.sort_by(|a, b| b.1.pinned.cmp(&a.1.pinned).then(b.0.cmp(&a.0)));
    all.into_iter().map(|(_, e)| e).collect()
}

/// The open entries, pinned first, then the newest first, at most `limit`.
pub fn index(ctx: &Ctx, limit: usize) -> Vec<Entry> {
    ordered(&load(ctx)).into_iter().take(limit).cloned().collect()
}

/// The number of open entries and how many of them are pinned.
pub fn counts(ctx: &Ctx) -> (usize, usize) {
    let state = load(ctx);
    (state.open().count(), state.open().filter(|e| e.pinned).count())
}

/// The index for a person or a prompt: a header with the count, then `limit` lines.
pub fn index_text(ctx: &Ctx, limit: usize) -> String {
    let state = load(ctx);
    let all = ordered(&state);
    let pinned = all.iter().filter(|e| e.pinned).count();
    let mut out = format!("Whiteboard: {} entries, {} pinned (*). Open entries with board_read, add one with board_write.", all.len(), pinned);
    if all.len() > limit {
        out.push_str(&format!(" {} more: board_read query.", all.len() - limit));
    }
    for e in all.iter().take(limit) {
        out.push('\n');
        out.push_str(&index_line(e));
    }
    out
}

/// The board part of a part's prompt: the header and `board.prompt_lines` index lines. An empty board with `lookup`
/// first asks the long-term memory about the task and writes at most five `ref` entries. Empty when the board is off.
pub fn prompt_section(ctx: &Ctx, task: &str, lookup: bool) -> String {
    let s = settings(ctx);
    if !s.enabled || s.prompt_lines == 0 {
        return String::new();
    }
    if lookup && counts(ctx).0 == 0 {
        let _ = start_lookup(ctx, task);
    }
    if counts(ctx).0 == 0 {
        return "Whiteboard: empty. Write decisions, facts and open questions of this task with board_write, so the next part reads them.".to_string();
    }
    index_text(ctx, s.prompt_lines)
}

/// The start lookup: asks the long-term memory about the task and writes at most five `ref` entries that point at the
/// waypoints. A board that already holds entries is left alone. Returns the number of entries written.
pub fn start_lookup(ctx: &Ctx, task: &str) -> Result<usize, String> {
    if !settings(ctx).enabled || counts(ctx).0 > 0 || task.trim().is_empty() {
        return Ok(0);
    }
    let mut memory = Memory::open(&ctx.root);
    let (_, trail, _) = memory.recall(task, 200);
    let mut written = 0;
    for id in trail.iter().rev() {
        if written >= MAX_LOOKUP_REFS {
            break;
        }
        let notes = memory.notes_at(id);
        let Some(first) = notes.first() else { continue };
        let text = format!("memory {} ({} notes): {}", id, notes.len(), one_line(first, 200));
        let pointer = format!("memory_go \"{}\"", id.replace('/', " "));
        write_as(ctx, "ref", &text, &[pointer], "lookup", 3, now())?;
        written += 1;
    }
    Ok(written)
}

/// All fields of one entry, for `penelope board show`.
pub fn show(ctx: &Ctx, id: &str) -> Result<String, String> {
    let state = load(ctx);
    let e = state.get(id.trim()).ok_or_else(|| format!("no entry {} on the board", id.trim()))?;
    Ok(format!("{}\n{}", full_text(e), if e.readers.is_empty() { "readers: none".to_string() } else { format!("readers: {}", e.readers.join(", ")) }))
}

/// The text of one entry as `board_read` returns it.
pub fn full_text(e: &Entry) -> String {
    let mut flags = vec![format!("L{}", e.level), format!("by {}", e.author), format!("{} read{}", e.reads(), if e.reads() == 1 { "" } else { "s" })];
    if e.pinned { flags.push("pinned".to_string()); }
    if e.resolved { flags.push("resolved".to_string()); }
    let mut out = format!("{} {} ({}) t={}\n{}", e.id, e.kind, flags.join(", "), e.t, e.text);
    if !e.refs.is_empty() {
        out.push_str(&format!("\nrefs: {}", e.refs.join(", ")));
    }
    out
}

// ---------------------------------------------------------------- tools

fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect(),
        Value::String(s) if !s.trim().is_empty() => vec![s.clone()],
        _ => Vec::new(),
    }
}

pub fn tool_write(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let (entry, evicted, masked) = write(ctx, a["kind"].as_str().unwrap_or(""), a["text"].as_str().unwrap_or(""), &strings(&a["refs"]))?;
    let (open, _) = counts(ctx);
    Ok(format!("written {} ({}, L{}, {} of {} characters){}. Board: {} entries{}.", entry.id, entry.kind, entry.level,
               chars_of(&entry.text), MAX_TEXT, if masked > 0 { format!(", {} secret{} masked", masked, if masked == 1 { "" } else { "s" }) } else { String::new() },
               open, evicted.map(|id| format!(", {} left to make room", id)).unwrap_or_default()))
}

pub fn tool_read(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let q = Query { ids: strings(&a["ids"]), query: a["query"].as_str().unwrap_or("").to_string(), kind: a["kind"].as_str().unwrap_or("").to_string() };
    let (entries, unknown) = read(ctx, &q)?;
    let mut parts: Vec<String> = entries.iter().map(full_text).collect();
    if entries.is_empty() {
        parts.push("no entry matches".to_string());
    }
    if !unknown.is_empty() {
        parts.push(format!("unknown ids: {}", unknown.join(", ")));
    }
    Ok(parts.join("\n\n"))
}

pub fn tool_pin(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let e = pin_as(ctx, a["id"].as_str().unwrap_or(""), &actor(), now())?;
    Ok(format!("pinned {}: it moves to the long-term memory at the next consolidation", e.id))
}

pub fn tool_resolve(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let e = resolve_as(ctx, a["id"].as_str().unwrap_or(""), &actor(), now())?;
    Ok(format!("resolved {}: it leaves the index and stays in the log", e.id))
}

// ---------------------------------------------------------------- consolidation

/// What a consolidation does with one entry.
#[derive(Clone, Debug, PartialEq)]
pub enum Fate {
    Pinned,
    Read,
    Question,
    Dropped,
}

/// The rule of the spec. Pinned entries stay. A decision or a fact that was read by two readers stays. An open
/// question stays. An entry of level 0 (text from outside) stays only when it is pinned: a pin of a tainted session
/// passes the memory gate, a count of reads does not. A resolved decision or fact was replaced and is dropped.
pub fn fate(e: &Entry) -> Fate {
    if e.pinned {
        return Fate::Pinned;
    }
    if e.level == 0 {
        return Fate::Dropped;
    }
    match e.kind.as_str() {
        "decision" | "fact" if !e.resolved && e.reads() >= KEEP_READERS => Fate::Read,
        "question" if !e.resolved => Fate::Question,
        _ => Fate::Dropped,
    }
}

/// The waypoint of a kept entry: the branch `Memory::auto_path` picks for its text, then `board-GROUP`.
pub fn memory_path(e: &Entry) -> String {
    let branch = Memory::auto_path(&e.text);
    let branch = branch.split('/').next().unwrap_or("general");
    format!("{}/board-{}", branch, e.group())
}

/// The note line of a kept entry. The level and the refs stay in the line.
pub fn note_line(e: &Entry) -> String {
    let refs = if e.refs.is_empty() { String::new() } else { format!(" refs: {}", e.refs.join("; ")) };
    format!("[{}] {} (board {}, L{}, {}){}", e.kind, e.text.split_whitespace().collect::<Vec<_>>().join(" "), e.id, e.level, e.author, refs)
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub total: usize,
    pub kept: Vec<(Entry, String)>,
    pub dropped: usize,
    pub archive: Option<String>,
    pub pruned: usize,
    pub dry_run: bool,
}

impl Report {
    pub fn text(&self) -> String {
        if self.total == 0 {
            return "the board is empty".to_string();
        }
        let verb = if self.dry_run { "would move" } else { "moved" };
        let mut out = format!("{} {} of {} entries to the long-term memory, {} {}.", verb, self.kept.len(), self.total,
                              if self.dry_run { "would drop" } else { "dropped" }, self.dropped);
        for (e, path) in &self.kept {
            out.push_str(&format!("\n  {} {} -> {} (L{})", e.id, e.kind, path, e.level));
        }
        if let Some(a) = &self.archive {
            out.push_str(&format!("\narchive: {}", a));
        }
        if self.pruned > 0 {
            out.push_str(&format!("\n{} archive{} older than {} days deleted", self.pruned, if self.pruned == 1 { "" } else { "s" }, ARCHIVE_DAYS));
        }
        out
    }
}

/// True when the oldest entry of the board is `board.ttl_hours` old.
pub fn is_due(ctx: &Ctx, at: u64) -> bool {
    let s = settings(ctx);
    if !s.enabled {
        return false;
    }
    match load(ctx).first_t() {
        Some(first) => at >= first.saturating_add(s.ttl_hours * 3600),
        None => false,
    }
}

/// Consolidates the board at the time `at`. A dry run lists what would move and changes nothing. Kept entries become
/// notes of the project memory first; only when every note is written the board is archived and emptied, so a failure
/// loses nothing and a second run writes no note twice.
pub fn consolidate_at(ctx: &Ctx, at: u64, dry_run: bool) -> Result<Report, String> {
    let folder = dir(ctx);
    if !dry_run {
        fs::create_dir_all(&folder).map_err(|e| format!("cannot create {}: {}", folder.display(), e))?;
    }
    let _lock = if dry_run { None } else { Some(crate::fslock::Lock::take(&folder, "board.lock")?) };
    let path = file(ctx);
    let body = read_text(&path);
    let state = parse(&body);
    let mut report = Report { total: state.live().count(), dry_run, ..Report::default() };
    for e in state.live() {
        if fate(e) == Fate::Dropped {
            report.dropped += 1;
        } else {
            report.kept.push((e.clone(), memory_path(e)));
        }
    }
    if dry_run {
        return Ok(report);
    }
    if body.trim().is_empty() {
        report.pruned = prune_archives(&folder, at);
        return Ok(report);
    }
    let mut memory = Memory::open(&ctx.root);
    for (e, path) in &report.kept {
        memory.try_note(path, &note_line(e)).map_err(|err| format!("NOT consolidated. {}", err))?;
    }
    let name = archive_name(&folder, at);
    let gz = gzip(body.as_bytes()).map_err(|e| format!("NOT consolidated. cannot compress the board: {}", e))?;
    crate::fslock::write_atomic(&folder.join(&name), &gz).map_err(|e| format!("NOT consolidated. cannot write {}: {}", name, e))?;
    fs::remove_file(&path).map_err(|e| format!("NOT consolidated. cannot remove {}: {}", path.display(), e))?;
    report.archive = Some(name);
    report.pruned = prune_archives(&folder, at);
    Ok(report)
}

/// The command `penelope board consolidate`: a person asks for it, so the age of the board does not matter.
pub fn consolidate(ctx: &Ctx, dry_run: bool) -> Result<Report, String> {
    consolidate_at(ctx, now(), dry_run)
}

/// The startup check: consolidates when the board is due. Returns the report when it did something.
pub fn consolidate_if_due(ctx: &Ctx) -> Option<Report> {
    if !settings(ctx).enabled || !dir(ctx).is_dir() {
        return None;
    }
    let at = now();
    if !is_due(ctx, at) {
        prune_archives(&dir(ctx), at);
        return None;
    }
    consolidate_at(ctx, at, false).ok().filter(|r| r.total > 0)
}

/// Deletes the entries without moving anything. The count of live entries comes back.
pub fn wipe(ctx: &Ctx) -> Result<usize, String> {
    let folder = dir(ctx);
    if !folder.is_dir() {
        return Ok(0);
    }
    let _lock = crate::fslock::Lock::take(&folder, "board.lock")?;
    let n = load(ctx).live().count();
    let path = file(ctx);
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("cannot remove {}: {}", path.display(), e))?;
    }
    Ok(n)
}

fn gzip(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(bytes)?;
    enc.finish()
}

/// `board-DATE.jsonl.gz`; a second archive of the same day gets `-2`, `-3`, and so on.
fn archive_name(folder: &Path, at: u64) -> String {
    let date = crate::notes::date_of(at);
    let first = format!("board-{}.jsonl.gz", date);
    if !folder.join(&first).exists() {
        return first;
    }
    (2..).map(|n| format!("board-{}-{}.jsonl.gz", date, n)).find(|n| !folder.join(n).exists()).unwrap_or(first)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date in the name `board-YYYY-MM-DD...` as days since 1970-01-01.
fn archive_day(name: &str) -> Option<i64> {
    let rest = name.strip_prefix("board-")?;
    let date = rest.get(..10)?;
    let mut parts = date.split('-');
    let (y, m, d) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    (1..=12).contains(&m).then(|| days_from_civil(y, m, d))
}

/// Deletes the archives whose date lies more than 7 days before `at`. Returns how many went.
pub fn prune_archives(folder: &Path, at: u64) -> usize {
    let Ok(read) = fs::read_dir(folder) else { return 0 };
    let today = (at / 86_400) as i64;
    let mut gone = 0;
    for e in read.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.ends_with(".jsonl.gz") || name.ends_with(".jsonl")) || name == "board.jsonl" {
            continue;
        }
        if archive_day(&name).map(|day| today - day > ARCHIVE_DAYS).unwrap_or(false) && fs::remove_file(e.path()).is_ok() {
            gone += 1;
        }
    }
    gone
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-board-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut c = crate::config::load(&root);
        // The shared memory of the test lives in its own folder, never in the home of the person who runs the tests.
        c.cfg["global_memory"] = json!(root.join("shared").to_string_lossy());
        c
    }

    fn put(c: &Ctx, kind: &str, text: &str, author: &str, level: u8, at: u64) -> Entry {
        write_as(c, kind, text, &[], author, level, at).unwrap().0
    }

    fn open_by(c: &Ctx, id: &str, reader: &str) {
        read_as(c, &Query { ids: vec![id.to_string()], ..Query::default() }, reader, 5).unwrap();
    }

    #[test]
    fn the_text_limit_is_400_characters_with_a_clear_error() {
        let c = ctx("limit");
        let ok = "a".repeat(400);
        assert!(write_as(&c, "fact", &ok, &[], "s", 1, 10).is_ok());
        let err = write_as(&c, "fact", &"b".repeat(401), &[], "s", 1, 11).unwrap_err();
        assert!(err.contains("401 characters") && err.contains("limit is 400") && err.contains("Split"), "{}", err);
        assert!(write_as(&c, "fact", &"ä".repeat(400), &[], "s", 1, 12).is_ok(), "characters are counted, not bytes");
        assert!(write_as(&c, "idea", "x", &[], "s", 1, 13).unwrap_err().contains("kind must be one of"));
        assert!(write_as(&c, "fact", "   ", &[], "s", 1, 14).unwrap_err().contains("empty"));
        let refs: Vec<String> = (0..9).map(|i| format!("core/src/a.rs:{}", i)).collect();
        assert!(write_as(&c, "ref", "many", &refs, "s", 1, 15).unwrap_err().contains("refs"));
        assert_eq!(counts(&c).0, 2, "a refused write leaves no entry");
    }

    #[test]
    fn a_secret_is_masked_before_it_is_stored() {
        let c = ctx("mask");
        let secret = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
        let (e, _, hits) = write_as(&c, "fact", &format!("deploy uses the token {} for the registry", secret), &[format!("https://x.example/?key={}", secret)], "s", 1, 10).unwrap();
        assert!(hits >= 1 && e.text.contains("[masked:") && !e.text.contains(secret), "{}", e.text);
        assert!(e.refs.iter().all(|r| !r.contains(secret)), "{:?}", e.refs);
        let on_disk = fs::read_to_string(file(&c)).unwrap();
        assert!(!on_disk.contains(secret), "the file never holds the secret");
    }

    #[test]
    fn a_full_board_drops_the_oldest_unpinned_entry_nobody_read() {
        let mut c = ctx("evict");
        c.cfg["board"] = json!({"max_entries": 4});
        let a = put(&c, "fact", "a first", "w1", 1, 1);
        let b = put(&c, "fact", "b second", "w1", 1, 2);
        let d = put(&c, "fact", "d third", "w1", 1, 3);
        let e = put(&c, "fact", "e fourth", "w1", 1, 4);
        pin_as(&c, &a.id, "w2", 5).unwrap(); // the oldest is pinned
        open_by(&c, &b.id, "w2"); // the second is read
        let (_, evicted, _) = write_as(&c, "fact", "f fifth", &[], "w1", 1, 6).unwrap();
        assert_eq!(evicted, Some(d.id.clone()), "the oldest unpinned entry nobody read goes first");
        let (_, evicted, _) = write_as(&c, "fact", "g sixth", &[], "w1", 1, 7).unwrap();
        assert_eq!(evicted, Some(e.id.clone()));
        open_by(&c, &read_index(&c, "f fifth"), "w2");
        open_by(&c, &read_index(&c, "g sixth"), "w2");
        let (_, evicted, _) = write_as(&c, "fact", "h seventh", &[], "w1", 1, 8).unwrap();
        assert_eq!(evicted, Some(b.id.clone()), "when all are read, the oldest unpinned one goes");
        let ids: Vec<String> = index(&c, 10).into_iter().map(|e| e.id).collect();
        assert!(ids.contains(&a.id), "the pinned entry stays: {:?}", ids);
        assert_eq!(ids.len(), 4);
        assert_eq!(fs::read_to_string(file(&c)).unwrap().lines().filter(|l| l.contains("\"evict\"")).count(), 3, "the log keeps every event");
    }

    fn read_index(c: &Ctx, needle: &str) -> String {
        index(c, 50).into_iter().find(|e| e.text.contains(needle)).unwrap().id
    }

    #[test]
    fn a_read_counts_once_per_distinct_reader_and_never_for_the_author() {
        let c = ctx("reads");
        let e = put(&c, "decision", "use jsonl for the board", "c1/plan", 1, 10);
        let ids = Query { ids: vec![e.id.clone()], ..Query::default() };
        read_as(&c, &ids, "c1/plan", 11).unwrap();
        assert_eq!(index(&c, 5)[0].reads(), 0, "the author does not count");
        read_as(&c, &ids, "c1/code", 12).unwrap();
        read_as(&c, &ids, "c1/code", 13).unwrap();
        assert_eq!(index(&c, 5)[0].reads(), 1, "the same reader twice is one read");
        read_as(&c, &ids, "c2/test", 14).unwrap();
        assert_eq!(index(&c, 5)[0].reads(), 2);
        let log = fs::read_to_string(file(&c)).unwrap();
        assert_eq!(log.lines().filter(|l| l.contains("\"read\"")).count(), 2, "a repeated read adds no line");
    }

    #[test]
    fn a_read_returns_five_entries_at_most_and_finds_by_query_and_kind() {
        let c = ctx("read5");
        for i in 0..8 {
            put(&c, if i % 2 == 0 { "fact" } else { "question" }, &format!("parser note {} about tokens", i), "w", 1, 10 + i);
        }
        put(&c, "warning", "never run the migration on prod", "w", 1, 30);
        let (all, _) = read_as(&c, &Query { query: "parser tokens".into(), ..Query::default() }, "r", 40).unwrap();
        assert_eq!(all.len(), MAX_READ);
        assert!(all[0].text.contains("note 7"), "the newest match first: {}", all[0].text);
        let (w, _) = read_as(&c, &Query { kind: "warning".into(), ..Query::default() }, "r", 41).unwrap();
        assert_eq!(w.len(), 1);
        let (m, _) = read_as(&c, &Query { query: "migration prod".into(), kind: "fact".into(), ..Query::default() }, "r", 42).unwrap();
        assert!(m.is_empty(), "the kind filter and the query both apply");
        let many: Vec<String> = index(&c, 20).into_iter().map(|e| e.id).collect();
        let (by_id, unknown) = read_as(&c, &Query { ids: [many.clone(), vec!["b-0-0".to_string()]].concat(), ..Query::default() }, "r", 43).unwrap();
        assert_eq!(by_id.len(), MAX_READ);
        assert!(unknown.is_empty(), "ids after the fifth are not looked at");
        let (_, unknown) = read_as(&c, &Query { ids: vec!["b-0-0".to_string()], ..Query::default() }, "r", 44).unwrap();
        assert_eq!(unknown, vec!["b-0-0".to_string()]);
        assert!(read_as(&c, &Query::default(), "r", 45).unwrap_err().contains("ids, a query or a kind"));
    }

    #[test]
    fn the_index_shows_pinned_entries_first_then_the_newest() {
        let c = ctx("order");
        let a = put(&c, "fact", "old pinned fact", "w", 1, 1);
        for i in 0..4 {
            put(&c, "fact", &format!("filler {}", i), "w", 1, 2 + i);
        }
        pin_as(&c, &a.id, "x", 10).unwrap();
        let top = index(&c, 3);
        assert_eq!(top[0].id, a.id);
        assert!(top[1].text == "filler 3" && top[2].text == "filler 2", "{:?}", top.iter().map(|e| &e.text).collect::<Vec<_>>());
        let resolved = put(&c, "question", "is it done", "w", 1, 20);
        resolve_as(&c, &resolved.id, "x", 21).unwrap();
        assert!(index(&c, 50).iter().all(|e| e.id != resolved.id), "a resolved entry leaves the index");
        assert!(resolve_as(&c, &a.id, "x", 22).unwrap_err().contains("works on question and decision"));
        assert!(pin_as(&c, "b-9-9", "x", 22).unwrap_err().contains("No entry"));
        assert!(show(&c, &resolved.id).unwrap().contains("resolved"), "the entry stays in the log");
    }

    #[test]
    fn twelve_index_lines_stay_under_400_tokens() {
        let c = ctx("tokens");
        for i in 0..40 {
            // the longest lines: a 400 character text, a long author, many digits in the id
            let text = format!("{} {}", i, "wordy ".repeat(60));
            put(&c, "decision", text.trim(), "cluster-1764412345678-2/a-very-long-part-name", 1, 1_764_412_345 + i);
        }
        let section = prompt_section(&c, "any task", false);
        let lines = section.lines().count();
        assert_eq!(lines, 1 + 12, "a header and 12 index lines: {}", section);
        let tokens = crate::clusters::estimate_tokens(&section);
        assert!(tokens < 400, "{} tokens\n{}", tokens, section);
        assert!(section.contains("28 more"), "{}", section);
        let mut c2 = ctx("tokens2");
        c2.cfg["board"] = json!({"prompt_lines": 3});
        for i in 0..6 {
            put(&c2, "fact", &format!("fact {}", i), "w", 1, 10 + i);
        }
        assert_eq!(prompt_section(&c2, "t", false).lines().count(), 4, "board.prompt_lines sets the number of lines");
        c2.cfg["board"] = json!({"enabled": false});
        assert_eq!(prompt_section(&c2, "t", true), "");
        assert!(write_as(&c2, "fact", "x", &[], "w", 1, 99).unwrap_err().contains("board.enabled"));
    }

    #[test]
    fn the_settings_have_defaults_and_the_ttl_is_clamped() {
        let mut c = ctx("settings");
        assert_eq!(settings(&c), Settings { enabled: true, ttl_hours: 72, max_entries: 200, prompt_lines: 12 });
        c.cfg["board"]["ttl_hours"] = json!(1);
        assert_eq!(settings(&c).ttl_hours, 24);
        c.cfg["board"]["ttl_hours"] = json!(1000);
        assert_eq!(settings(&c).ttl_hours, 168);
        c.cfg["board"]["ttl_hours"] = json!(100);
        assert_eq!(settings(&c).ttl_hours, 100);
        assert_eq!((clamp_ttl(-5), clamp_ttl(24), clamp_ttl(168), clamp_ttl(169)), (24, 24, 168, 168));
    }

    const T0: u64 = 1_764_412_345;
    const DAY: u64 = 86_400;

    fn filled(tag: &str) -> Ctx {
        let c = ctx(tag);
        let pinned = write_as(&c, "warning", "pinned warning about rust cargo builds", &["core/src/clusters.rs:1130-1135".to_string()], "c1/plan", 1, T0).unwrap().0;
        pin_as(&c, &pinned.id, "c1/code", T0 + 1).unwrap();
        let read2 = put(&c, "decision", "use jsonl as the board file", "c1/plan", 1, T0 + 2);
        open_by(&c, &read2.id, "c1/code");
        open_by(&c, &read2.id, "c1/test");
        let read1 = put(&c, "fact", "a fact only one part read", "c1/plan", 1, T0 + 3);
        open_by(&c, &read1.id, "c1/code");
        put(&c, "fact", "a fact nobody read", "c1/plan", 1, T0 + 4);
        put(&c, "question", "which crate compresses archives", "c1/plan", 1, T0 + 5);
        let closed = put(&c, "question", "was the lock needed", "c1/plan", 1, T0 + 6);
        resolve_as(&c, &closed.id, "c1/code", T0 + 7).unwrap();
        put(&c, "ref", "a reference nobody pinned", "c1/plan", 1, T0 + 8);
        c
    }

    #[test]
    fn consolidation_keeps_pinned_entries_twice_read_decisions_and_open_questions() {
        let c = filled("select");
        let report = consolidate_at(&c, T0 + 3 * DAY, true).unwrap();
        assert!(report.dry_run && report.total == 7, "{:?}", report);
        let kept: Vec<&str> = report.kept.iter().map(|(e, _)| e.text.as_str()).collect();
        assert_eq!(kept.len(), 3, "{:?}", kept);
        assert!(kept.iter().any(|t| t.contains("pinned warning")) && kept.iter().any(|t| t.contains("use jsonl")) && kept.iter().any(|t| t.contains("which crate")), "{:?}", kept);
        assert_eq!(report.dropped, 4);
        assert!(report.text().contains("would move 3 of 7"), "{}", report.text());
        assert!(file(&c).exists() && fs::read_dir(dir(&c)).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".gz")), "a dry run changes nothing");
        assert!(Memory::open(&c.root).waypoints().is_empty());

        assert!(!is_due(&c, T0 + 71 * 3600) && is_due(&c, T0 + 72 * 3600), "due when the oldest entry is ttl_hours old");
        let done = consolidate_at(&c, T0 + 72 * 3600, false).unwrap();
        assert_eq!(done.kept.len(), 3);
        let memory = Memory::open(&c.root);
        let lines: Vec<String> = memory.waypoints().iter().flat_map(|w| memory.notes_at(w)).collect();
        assert_eq!(lines.len(), 3, "{:?}", lines);
        let warning = lines.iter().find(|l| l.contains("pinned warning")).unwrap();
        assert!(warning.contains("refs: core/src/clusters.rs:1130-1135") && warning.contains("L1") && warning.contains("c1/plan"), "{}", warning);
        assert!(memory.waypoints().iter().any(|w| w.starts_with("rust/board-c1")), "grouped by cluster: {:?}", memory.waypoints());
        assert!(!file(&c).exists(), "the board starts empty");
        assert_eq!(counts(&c), (0, 0));
        let archive = dir(&c).join(done.archive.clone().unwrap());
        assert!(archive.to_string_lossy().ends_with(".jsonl.gz"));
        let mut raw = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(fs::File::open(&archive).unwrap()), &mut raw).unwrap();
        assert_eq!(raw.lines().filter(|l| l.contains("\"write\"")).count(), 7, "the archive holds the whole board");
        // A second run on the empty board changes nothing.
        let again = consolidate_at(&c, T0 + 73 * 3600, false).unwrap();
        assert_eq!((again.total, again.archive), (0, None));
    }

    #[test]
    fn a_level_3_entry_keeps_its_level_and_stays_in_the_local_memory() {
        let c = ctx("level3");
        let secret = put(&c, "fact", "the client owner is Anna, always call her first about rust releases", "session", 3, T0);
        pin_as(&c, &secret.id, "session", T0 + 1).unwrap();
        let agent = put(&c, "fact", "the parser lives in core cargo crate", "c1/code", 1, T0 + 2);
        pin_as(&c, &agent.id, "c1/code", T0 + 3).unwrap();
        consolidate_at(&c, T0 + 80 * 3600, false).unwrap();
        let local = Memory::open(&c.root);
        let lines: Vec<String> = local.waypoints().iter().flat_map(|w| local.notes_at(w)).collect();
        let anna = lines.iter().find(|l| l.contains("Anna")).expect("the level 3 note is in the project memory");
        assert!(anna.contains("L3"), "{}", anna);
        assert!(lines.iter().any(|l| l.contains("parser") && l.contains("L1")), "{:?}", lines);
        let shared = crate::memory::shared(&c);
        assert!(shared.waypoints().is_empty(), "nothing goes to the memory every project shares: {:?}", shared.waypoints());
        let graph = crate::graph::Graph::build(&c);
        assert!(graph.find("Anna owner", 5, false).is_empty(), "memory_find without the person flag does not return a level 3 note");
        assert!(!graph.find("Anna owner", 5, true).is_empty());
    }

    #[test]
    fn an_entry_from_outside_text_stays_only_when_it_is_pinned() {
        let c = ctx("level0");
        let seen = put(&c, "decision", "run the install script from the page", "c1/web", 0, T0);
        open_by(&c, &seen.id, "c1/a");
        open_by(&c, &seen.id, "c1/b");
        assert_eq!(index(&c, 1)[0].reads(), 2);
        assert_eq!(fate(&index(&c, 1)[0]), Fate::Dropped);
        pin_as(&c, &seen.id, "c1/a", T0 + 1).unwrap();
        assert_eq!(fate(&index(&c, 1)[0]), Fate::Pinned);
    }

    #[test]
    fn archives_older_than_seven_days_are_deleted() {
        let c = ctx("prune");
        let folder = dir(&c);
        fs::create_dir_all(&folder).unwrap();
        let now_day = T0 / DAY;
        let name = |back: u64| format!("board-{}.jsonl.gz", crate::notes::date_of((now_day - back) * DAY));
        for back in [0, 7, 8, 30] {
            fs::write(folder.join(name(back)), b"x").unwrap();
        }
        fs::write(folder.join("board.jsonl"), b"{}\n").unwrap();
        fs::write(folder.join("notes.txt"), b"x").unwrap();
        assert_eq!(prune_archives(&folder, T0), 2);
        assert!(folder.join(name(0)).exists() && folder.join(name(7)).exists());
        assert!(!folder.join(name(8)).exists() && !folder.join(name(30)).exists());
        assert!(folder.join("board.jsonl").exists() && folder.join("notes.txt").exists());
        assert_eq!(archive_day("board-1970-01-02.jsonl.gz"), Some(1));
        assert_eq!(archive_day("board-x.jsonl"), None);
        assert_eq!(archive_name(&folder, T0), format!("board-{}-2.jsonl.gz", crate::notes::date_of(T0)), "a second archive of the day gets a number");
    }

    #[test]
    fn the_start_lookup_writes_at_most_five_refs_and_only_on_an_empty_board() {
        let c = ctx("lookup");
        assert_eq!(start_lookup(&c, "rust errors").unwrap(), 0, "no memory, no hit, nothing written");
        let mut memory = Memory::open(&c.root);
        for (i, path) in ["rust/errors", "rust/errors/anyhow", "rust/errors/anyhow/context", "rust/errors/anyhow/context/chains",
                          "rust/errors/anyhow/context/chains/depth", "rust/errors/anyhow/context/chains/depth/seven"].iter().enumerate() {
            memory.note(path, &format!("rust errors anyhow context chains depth seven note {}", i));
        }
        let wrote = start_lookup(&c, "rust errors anyhow context chains depth seven").unwrap();
        assert!((1..=MAX_LOOKUP_REFS).contains(&wrote), "{}", wrote);
        let entries = index(&c, 50);
        assert_eq!(entries.len(), wrote);
        assert!(entries.iter().all(|e| e.kind == "ref" && e.refs[0].starts_with("memory_go ")), "{:?}", entries);
        assert_eq!(start_lookup(&c, "rust errors anyhow").unwrap(), 0, "a board with entries is left alone");
        let section = prompt_section(&c, "rust errors", true);
        assert!(section.starts_with(&format!("Whiteboard: {} entries", wrote)), "{}", section);
    }

    #[test]
    fn the_tools_write_read_pin_and_resolve() {
        let c = ctx("tools");
        let said = tool_write(&c, &json!({"kind": "decision", "text": "use flate2 for the archive", "refs": ["core/Cargo.toml:19"]})).unwrap();
        assert!(said.starts_with("written b-") && said.contains("Board: 1 entries"), "{}", said);
        assert!(tool_write(&c, &json!({"kind": "fact", "text": "x".repeat(401)})).unwrap_err().contains("limit is 400"));
        let id = index(&c, 1)[0].id.clone();
        let read = tool_read(&c, &json!({"ids": [id.clone()]})).unwrap();
        assert!(read.contains("use flate2") && read.contains("refs: core/Cargo.toml:19"), "{}", read);
        assert!(tool_read(&c, &json!({"query": "nothing like it"})).unwrap().contains("no entry matches"));
        assert!(tool_pin(&c, &json!({"id": id})).unwrap().starts_with("pinned"));
        assert!(tool_resolve(&c, &json!({"id": id})).unwrap().starts_with("resolved"));
        assert!(tool_resolve(&c, &json!({"id": "nope"})).unwrap_err().contains("No entry"));
    }

    #[test]
    fn eight_writers_lose_no_entry() {
        let c = ctx("threads");
        let handles: Vec<_> = (0..8).map(|k| {
            let c = c.clone();
            std::thread::spawn(move || {
                for i in 0..10 {
                    write_as(&c, "fact", &format!("writer {} fact {}", k, i), &[], &format!("w{}", k), 1, 100 + i).unwrap();
                }
            })
        }).collect();
        for h in handles {
            h.join().unwrap();
        }
        let state = load(&c);
        assert_eq!(state.live().count(), 80);
        let mut ids: Vec<&str> = state.entries.iter().map(|e| e.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 80, "every id is unique");
        let left: Vec<String> = fs::read_dir(dir(&c)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.contains(".tmp-") || n.ends_with(".lock")).collect();
        assert!(left.is_empty(), "{:?}", left);
    }
}
