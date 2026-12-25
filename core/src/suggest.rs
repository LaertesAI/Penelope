//! Suggestions of the main model: a follow-up it found on the way. The tool `suggest` only writes a card; it starts
//! nothing. The person starts or dismisses a card in the app or with `/suggest` in the terminal. The cards of a session
//! lie in `suggest/KEY.json`, so a reopened session shows the open ones.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::cell::Cell;

/// Open cards of one session at most.
pub const MAX_OPEN: usize = 3;
pub const KINDS: [&str; 3] = ["subsession", "next_step", "task"];
const TITLE_MAX: usize = 80;
const WHY_MAX: usize = 160;
const PROMPT_MAX: usize = 2000;
/// Stored cards of one session, open or closed. The closed ones keep a dismissed idea from coming back.
const KEEP: usize = 40;

thread_local! {
    static IN_TOOL: Cell<bool> = const { Cell::new(false) };
}

/// Runs a tool call of a model. `take` refuses inside it: a model never starts its own suggestion.
pub fn as_tool_call<T>(f: impl FnOnce() -> T) -> T {
    let before = IN_TOOL.with(|t| t.replace(true));
    let out = f();
    IN_TOOL.with(|t| t.set(before));
    out
}

/// True in a tool call, or in a process a turn started (its MCP server and the commands below it).
fn model_is_calling() -> bool {
    IN_TOOL.with(Cell::get) || ["PENELOPE_SESSION", "PENELOPE_TURN", "PENELOPE_ROLE", "PENELOPE_MODE"].iter().any(|k| std::env::var_os(k).is_some())
}

fn name_of(key: &str) -> String {
    key.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect()
}

fn dir(ctx: &Ctx) -> std::path::PathBuf {
    ctx.root.join("suggest")
}

fn path(ctx: &Ctx, key: &str) -> std::path::PathBuf {
    dir(ctx).join(format!("{}.json", name_of(key)))
}

fn load(ctx: &Ctx, key: &str) -> Vec<Value> {
    std::fs::read_to_string(path(ctx, key)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// Reads the cards under a lock, lets `f` change them and writes them back atomically.
fn update<T>(ctx: &Ctx, key: &str, f: impl FnOnce(&mut Vec<Value>) -> Result<T, String>) -> Result<T, String> {
    std::fs::create_dir_all(dir(ctx)).map_err(|e| format!("cannot write suggestions: {}", e))?;
    let _lock = crate::fslock::Lock::take(&ctx.root, "suggest.lock")?;
    let mut all = load(ctx, key);
    let out = f(&mut all)?;
    let text = serde_json::to_string(&all).map_err(|e| e.to_string())?;
    crate::fslock::write_atomic(&path(ctx, key), text.as_bytes()).map_err(|e| format!("cannot write suggestions: {}", e))?;
    Ok(out)
}

/// The chat session of a tool call. The first turn of a `claude` chat has no session id yet; its cards wait under the
/// key of the chat until `bind` moves them.
fn key_of(ctx: &Ctx) -> Option<String> {
    let cfg = |k: &str| ctx.cfg[k].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    cfg("_caller_session")
        .or_else(|| cfg("_session"))
        .or_else(|| Some(crate::gates::live_session()).filter(|s| !s.is_empty()))
        .or_else(|| std::env::var("PENELOPE_SESSION").ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| cfg("_caller").map(|c| format!("key-{}", c)))
}

fn one_line(text: &str, max: usize) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect()
}

fn same(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    norm(a) == norm(b)
}

fn is_open(c: &Value) -> bool {
    c["state"] == "open"
}

/// The tool `suggest`.
pub fn tool(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let title = one_line(a["title"].as_str().unwrap_or(""), TITLE_MAX);
    let prompt: String = a["prompt"].as_str().unwrap_or("").trim().chars().take(PROMPT_MAX).collect();
    let why = one_line(a["why"].as_str().unwrap_or(""), WHY_MAX);
    let kind = a["kind"].as_str().unwrap_or("");
    if title.is_empty() || prompt.is_empty() || !KINDS.contains(&kind) {
        return Err(format!("NOT suggested. title, prompt and kind ({}) are needed.", KINDS.join(", ")));
    }
    let Some(key) = key_of(ctx) else { return Err("NOT suggested. This call has no chat session.".to_string()) };
    let taint = crate::gates::snapshot().map(|t| t.source).or_else(|| ctx.cfg["_gate_taint"].as_str().map(String::from));
    let mode = crate::modes::current(ctx).unwrap_or_default();
    update(ctx, &key, |all| {
        if all.iter().any(|c| same(c["title"].as_str().unwrap_or(""), &title) || same(c["prompt"].as_str().unwrap_or(""), &prompt)) {
            return Err("NOT suggested. This one was suggested before.".to_string());
        }
        if all.iter().filter(|c| is_open(c)).count() >= MAX_OPEN {
            return Err(format!("NOT suggested. {} suggestions are open already.", MAX_OPEN));
        }
        let id = all.iter().filter_map(|c| c["id"].as_u64()).max().unwrap_or(0) + 1;
        all.push(json!({"id": id, "kind": kind, "title": title, "prompt": prompt, "why": why, "state": "open", "mode": mode, "tainted": taint}));
        while all.len() > KEEP {
            let Some(at) = all.iter().position(|c| !is_open(c)) else { break };
            all.remove(at);
        }
        Ok("suggested. The person decides; nothing has started.".to_string())
    })
}

/// The open cards of a session, oldest first.
pub fn open(ctx: &Ctx, session: &str) -> Vec<Value> {
    if session.is_empty() {
        return Vec::new();
    }
    load(ctx, session).into_iter().filter(is_open).collect()
}

/// Moves the cards of the chat `caller` to the session it became.
pub fn bind(ctx: &Ctx, caller: &str, session: &str) {
    let from = format!("key-{}", caller);
    if caller.is_empty() || session.is_empty() || !path(ctx, &from).exists() {
        return;
    }
    let cards = load(ctx, &from);
    let moved = update(ctx, session, |all| {
        for mut card in cards {
            if all.iter().any(|c| same(c["title"].as_str().unwrap_or(""), card["title"].as_str().unwrap_or(""))) {
                continue;
            }
            if is_open(&card) && all.iter().filter(|c| is_open(c)).count() >= MAX_OPEN {
                continue;
            }
            card["id"] = json!(all.iter().filter_map(|c| c["id"].as_u64()).max().unwrap_or(0) + 1);
            all.push(card);
        }
        Ok(())
    });
    if moved.is_ok() {
        let _ = std::fs::remove_file(path(ctx, &from));
    }
}

fn close(ctx: &Ctx, session: &str, id: u64, state: &str) -> Result<Value, String> {
    update(ctx, session, |all| match all.iter_mut().find(|c| c["id"].as_u64() == Some(id) && is_open(c)) {
        Some(card) => {
            card["state"] = json!(state);
            Ok(card.clone())
        }
        None => Err(format!("no open suggestion {} in this session.", id)),
    })
}

pub fn dismiss(ctx: &Ctx, session: &str, id: u64) -> Result<(), String> {
    close(ctx, session, id, "dismissed").map(|_| ())
}

pub fn drop_session(ctx: &Ctx, session: &str) {
    if !session.is_empty() {
        let _ = std::fs::remove_file(path(ctx, session));
    }
}

fn newest_id(ctx: &Ctx, session: &str) -> u64 {
    load(ctx, session).iter().filter_map(|c| c["id"].as_u64()).max().unwrap_or(0)
}

/// The open cards of a session newer than card `after`, numbered for the terminal, with the newest number. None when
/// there is nothing new.
pub fn listing(ctx: &Ctx, session: &str, after: u64) -> Option<(String, u64)> {
    let lines: Vec<String> = open(ctx, session).iter().filter(|c| c["id"].as_u64().unwrap_or(0) > after).map(|c| {
        let why = c["why"].as_str().filter(|w| !w.is_empty()).map(|w| format!(" · {}", w)).unwrap_or_default();
        format!("{}. {} ({}){}", c["id"], c["title"].as_str().unwrap_or(""), c["kind"].as_str().unwrap_or("").replace('_', " "), why)
    }).collect();
    (!lines.is_empty()).then(|| (format!("{}\n/suggest N starts one, /suggest drop N dismisses it", lines.join("\n")), newest_id(ctx, session)))
}

/// What `/suggest [N | drop N]` in the terminal leads to.
pub enum Typed {
    Said(String),
    Start(Start),
}

pub fn typed(ctx: &Ctx, session: &str, rest: &str) -> Result<Typed, String> {
    if session.is_empty() {
        return Err("no suggestion yet: this session has no answer.".to_string());
    }
    let words: Vec<&str> = rest.split_whitespace().collect();
    let number = |w: &str| w.trim_start_matches('#').parse::<u64>().map_err(|_| "usage: /suggest [N | drop N]".to_string());
    match words.as_slice() {
        [] => Ok(Typed::Said(listing(ctx, session, 0).map(|(t, _)| t).unwrap_or_else(|| "no open suggestion.".to_string()))),
        ["drop", n] => {
            dismiss(ctx, session, number(n)?)?;
            Ok(Typed::Said("dismissed".to_string()))
        }
        [n] => take(ctx, session, number(n)?).map(Typed::Start),
        _ => Err("usage: /suggest [N | drop N]".to_string()),
    }
}

/// What a front end needs to carry out a card the person started.
#[derive(Clone, Debug, PartialEq)]
pub struct Start {
    pub kind: String,
    pub title: String,
    pub prompt: String,
    /// The session the card belongs to.
    pub parent: String,
    /// The mode of that session. A subsession runs in it, so it has no tool its parent lacks.
    pub mode: String,
    /// The outside text the parent had read when the card was written, or has read since.
    pub tainted: Option<String>,
}

/// What a chat carries until its first recorded turn links it to its parent.
#[derive(Clone, Debug, PartialEq)]
pub struct ChildOf {
    pub parent: String,
    pub title: String,
}

impl Start {
    /// A card of kind `task` becomes a card of the task board, marked when its text followed outside text.
    pub fn file_task(&self, ctx: &Ctx) -> Result<String, String> {
        let card = crate::tasks::add_tainted(ctx, &self.title, &self.prompt, &[], "", self.tainted.as_deref().unwrap_or(""))?;
        Ok(format!("task card {} added: {}", card.id, card.title))
    }

    /// Makes `chat` the subsession of this card: the mode and the taint of the parent, and the link to it.
    pub fn prepare(&self, chat: &mut crate::backend::Chat) {
        chat.mode = self.mode.clone();
        chat.set_taint(self.tainted.clone());
        chat.child_of = Some(ChildOf { parent: self.parent.clone(), title: self.title.clone() });
    }
}

/// Starts card `id` of `session` for the person. Refused inside a tool call and in a process of a turn. A subsession at
/// the deepest level is refused and stays open.
pub fn take(ctx: &Ctx, session: &str, id: u64) -> Result<Start, String> {
    take_as(ctx, session, id, model_is_calling())
}

fn take_as(ctx: &Ctx, session: &str, id: u64, by_model: bool) -> Result<Start, String> {
    if by_model {
        return Err("NOT started. Only the person starts a suggestion.".to_string());
    }
    let card = open(ctx, session).into_iter().find(|c| c["id"].as_u64() == Some(id))
        .ok_or_else(|| format!("no open suggestion {} in this session.", id))?;
    let kind = card["kind"].as_str().unwrap_or("").to_string();
    if kind == "subsession" && crate::sessions::level(ctx, session) >= crate::sessions::MAX_LEVEL {
        return Err(format!("NOT started. Subsessions are {} levels deep at most.", crate::sessions::MAX_LEVEL));
    }
    let entry = crate::sessions::all(ctx).into_iter().find(|s| s["id"].as_str() == Some(session));
    let mode = [entry.as_ref().and_then(|e| e["mode"].as_str()), card["mode"].as_str()].into_iter().flatten()
        .find(|m| crate::modes::valid(m)).unwrap_or("chat").to_string();
    let tainted = crate::gates::load_session(ctx, session).or_else(|| card["tainted"].as_str().map(str::to_string));
    close(ctx, session, id, "started")?;
    Ok(Start { kind, title: card["title"].as_str().unwrap_or("").to_string(), prompt: card["prompt"].as_str().unwrap_or("").to_string(),
               parent: session.to_string(), mode, tainted })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-suggest-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut c = crate::config::load(&root);
        c.cfg["_caller_session"] = json!("s1");
        c
    }

    fn card(title: &str) -> Value {
        json!({"title": title, "prompt": format!("do {}", title), "why": "found on the way", "kind": "subsession"})
    }

    #[test]
    fn three_open_suggestions_and_no_duplicate() {
        let c = ctx("limit");
        for t in ["one", "two", "three"] {
            tool(&c, &card(t)).unwrap();
        }
        assert!(tool(&c, &card("four")).unwrap_err().contains("3 suggestions are open"));
        dismiss(&c, "s1", 1).unwrap();
        assert!(tool(&c, &card("One!")).unwrap_err().contains("before"), "a dismissed idea does not come back");
        tool(&c, &card("four")).unwrap();
        assert_eq!(open(&c, "s1").iter().map(|c| c["title"].clone()).collect::<Vec<_>>(), vec![json!("two"), json!("three"), json!("four")]);
    }

    #[test]
    fn a_model_cannot_start_its_own_suggestion() {
        let c = ctx("guard");
        tool(&c, &card("one")).unwrap();
        // No tool starts one: the only tool of this module adds a card, and extra fields change nothing.
        assert!(crate::spec::names().iter().filter(|n| n.starts_with("suggest")).eq([&"suggest"]));
        let said = crate::route::dispatch_as(&c, "lead", "suggest", &json!({"title": "x", "prompt": "y", "kind": "start", "id": 1}));
        assert!(said.is_err(), "{:?}", said);
        assert!(as_tool_call(|| take(&c, "s1", 1)).unwrap_err().contains("Only the person"));
        assert!(take_as(&c, "s1", 1, true).is_err());
        assert_eq!(open(&c, "s1").len(), 1, "the card is still open");
        let start = take_as(&c, "s1", 1, false).unwrap();
        assert_eq!((start.kind.as_str(), start.parent.as_str(), start.mode.as_str()), ("subsession", "s1", "chat"));
        assert!(open(&c, "s1").is_empty() && take_as(&c, "s1", 1, false).is_err(), "a card starts once");
    }

    #[test]
    fn a_subsession_takes_the_mode_and_the_taint_of_its_parent_and_stops_at_level_three() {
        let c = ctx("rights");
        for id in ["s1", "s2", "s3"] {
            crate::sessions::record_full(&c, id, id, 1, (1, 1), 0.0, "work").unwrap();
        }
        crate::gates::save_session(&c, "s1", Some("web page"));
        tool(&c, &card("one")).unwrap();
        let start = take_as(&c, "s1", 1, false).unwrap();
        let mut chat = crate::backend::Chat::new();
        start.prepare(&mut chat);
        assert_eq!((chat.mode.as_str(), chat.tainted(), chat.child_of.map(|c| c.parent)), ("work", true, Some("s1".to_string())));
        crate::sessions::set_parent(&c, "s2", "s1", "suggested").unwrap();
        crate::sessions::set_parent(&c, "s3", "s2", "suggested").unwrap();
        let mut deep = c.clone();
        deep.cfg["_caller_session"] = json!("s3");
        tool(&deep, &card("two")).unwrap();
        assert!(take_as(&c, "s3", 1, false).unwrap_err().contains("3 levels"));
        assert_eq!(open(&c, "s3").len(), 1);
    }

    #[test]
    fn cards_of_a_first_turn_move_to_the_session_and_leave_with_it() {
        let mut c = ctx("bind");
        c.cfg["_caller_session"] = Value::Null;
        c.cfg["_caller"] = json!("chat-7");
        tool(&c, &card("one")).unwrap();
        bind(&c, "chat-7", "s9");
        assert_eq!(open(&c, "s9").len(), 1);
        crate::sessions::record(&c, "s9", "x", 1, (1, 1)).unwrap();
        assert!(crate::sessions::delete(&c, "s9"));
        assert!(open(&c, "s9").is_empty());
    }
}
