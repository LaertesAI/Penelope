//! The inbox: one JSON line per event in `.penelope/inbox.jsonl`.
//!
//! Factories, clusters, workflows, the memory and the sessions write here when something happened that a person
//! wants to see later, and a session can leave a message for another one. The file is append-only under the lock
//! `inbox.lock`; above 2000 lines it is cut to the newest 1000. Which events a person has read is a second file,
//! `inbox-read.json` (a list of ids), so an append never rewrites a line.
//!
//! An event with an empty `session` is for everyone. With `notify.desktop` on, a push also shows a desktop
//! notification for the kinds in `notify.kinds`; a notification that fails never fails the push.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

/// The kinds of event. `question_waiting` has no producer yet; the kind is reserved for the front ends.
pub const KINDS: &[&str] = &["factory_done", "factory_failed", "cluster_done", "workflow_done", "memory_updated", "skill_learned",
                             "question_waiting", "message"];

/// The kinds that show a desktop notification when `notify.kinds` is not set.
pub const NOTIFY_KINDS: &[&str] = &["factory_done", "factory_failed", "cluster_done", "workflow_done", "message"];

/// Above this many lines the file is cut to `KEEP`.
const MAX_LINES: usize = 2000;
const KEEP: usize = 1000;
/// Every event line is longer than 100 bytes, so a smaller file cannot hold `MAX_LINES` lines and is not counted.
const COUNT_ABOVE_BYTES: u64 = 200_000;
/// The read list keeps this many ids, the newest.
const READ_KEEP: usize = 4000;

fn path(ctx: &Ctx) -> PathBuf {
    ctx.root.join("inbox.jsonl")
}

fn read_path(ctx: &Ctx) -> PathBuf {
    ctx.root.join("inbox-read.json")
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `NANOS-PID`. The nanos never repeat inside one process, so two pushes in the same tick keep two ids.
fn new_id() -> String {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut last = LAST.load(std::sync::atomic::Ordering::SeqCst);
    loop {
        let next = nanos.max(last + 1);
        match LAST.compare_exchange(last, next, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst) {
            Ok(_) => return format!("{}-{}", next, std::process::id()),
            Err(seen) => last = seen,
        }
    }
}

fn cut(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// Every stored event, oldest first, `read` as the read list says.
fn load_all(ctx: &Ctx) -> Vec<Value> {
    let read = read_ids(ctx);
    let Ok(text) = fs::read_to_string(path(ctx)) else { return Vec::new() };
    text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| v["id"].is_string()).map(|mut v| {
        let is_read = v["read"].as_bool().unwrap_or(false) || v["id"].as_str().map(|id| read.iter().any(|r| r == id)).unwrap_or(false);
        v["read"] = json!(is_read);
        v
    }).collect()
}

fn read_ids(ctx: &Ctx) -> Vec<String> {
    fs::read_to_string(read_path(ctx)).ok().and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok()).unwrap_or_default()
}

fn write_ids(ctx: &Ctx, ids: &[String]) -> Result<(), String> {
    let from = ids.len().saturating_sub(READ_KEEP);
    let text = serde_json::to_string(&ids[from..]).map_err(|e| e.to_string())?;
    crate::fslock::write_atomic(&read_path(ctx), text.as_bytes()).map_err(|e| format!("cannot write inbox-read.json: {}", e))
}

fn for_session(event: &Value, session: Option<&str>) -> bool {
    match session {
        None => true,
        Some(s) => {
            let target = event["session"].as_str().unwrap_or("");
            target.is_empty() || target == s
        }
    }
}

/// Adds one event. `session` names the session it is for, empty for everyone. `from` is the sender, `ref` what the
/// event is about (a factory name, a cluster id, a workflow run id, a note path). Returns the event as stored.
pub fn push(ctx: &Ctx, kind: &str, title: &str, text: &str, session: &str, from: &str, r#ref: &str) -> Result<Value, String> {
    if !KINDS.contains(&kind) {
        return Err(format!("NOT pushed. kind {} is none of {}.", kind, KINDS.join(", ")));
    }
    let event = json!({"id": new_id(), "at": now(), "kind": kind, "title": cut(title.trim(), 200), "text": cut(text.trim(), 4000),
                       "session": session.trim(), "from": cut(from.trim(), 120), "ref": cut(r#ref.trim(), 300), "read": false});
    fs::create_dir_all(&ctx.root).map_err(|e| format!("cannot make {}: {}", ctx.root.display(), e))?;
    {
        let _lock = crate::fslock::Lock::take(&ctx.root, "inbox.lock")?;
        use std::io::Write;
        let mut file = fs::OpenOptions::new().create(true).append(true).open(path(ctx)).map_err(|e| format!("cannot write inbox.jsonl: {}", e))?;
        writeln!(file, "{}", event).map_err(|e| format!("cannot write inbox.jsonl: {}", e))?;
        drop(file);
        if fs::metadata(path(ctx)).map(|m| m.len()).unwrap_or(0) > COUNT_ABOVE_BYTES {
            rotate(ctx);
        }
    }
    notify(ctx, kind, event["title"].as_str().unwrap_or(""), event["text"].as_str().unwrap_or(""));
    Ok(event)
}

/// Cuts the file to the newest `KEEP` lines when it holds more than `MAX_LINES`. The caller holds the lock.
fn rotate(ctx: &Ctx) {
    let Ok(text) = fs::read_to_string(path(ctx)) else { return };
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() <= MAX_LINES {
        return;
    }
    let kept = &lines[lines.len() - KEEP..];
    let mut body = kept.join("\n");
    body.push('\n');
    if crate::fslock::write_atomic(&path(ctx), body.as_bytes()).is_err() {
        return;
    }
    // The read list forgets the ids that are gone.
    let ids = read_ids(ctx);
    if !ids.is_empty() {
        let alive: Vec<String> = ids.into_iter().filter(|id| kept.iter().any(|l| l.contains(&format!("\"{}\"", id)))).collect();
        let _ = write_ids(ctx, &alive);
    }
}

/// The events, newest first. `unread_only` keeps the unread ones; `session` keeps the events for that session and
/// those for everyone (an empty `session` field); `None` keeps all. At most `limit` rows.
pub fn list(ctx: &Ctx, unread_only: bool, session: Option<&str>, limit: usize) -> Vec<Value> {
    load_all(ctx).into_iter().rev()
        .filter(|e| for_session(e, session) && (!unread_only || e["read"] != json!(true)))
        .take(limit).collect()
}

/// Marks the events with these ids as read. Returns how many changed from unread to read.
pub fn mark_read(ctx: &Ctx, ids: &[String]) -> usize {
    if ids.is_empty() {
        return 0;
    }
    let Ok(_lock) = crate::fslock::Lock::take(&ctx.root, "inbox.lock") else { return 0 };
    let all = load_all(ctx);
    let mut read = read_ids(ctx);
    let mut changed = 0;
    for id in ids {
        if all.iter().any(|e| e["id"].as_str() == Some(id.as_str()) && e["read"] != json!(true)) && !read.contains(id) {
            read.push(id.clone());
            changed += 1;
        }
    }
    if changed > 0 && write_ids(ctx, &read).is_err() {
        return 0;
    }
    changed
}

/// Marks every unread event as read; with a session, the events for that session and for everyone.
pub fn mark_all_read(ctx: &Ctx, session: Option<&str>) -> usize {
    let ids: Vec<String> = list(ctx, true, session, usize::MAX).iter().filter_map(|e| e["id"].as_str().map(str::to_string)).collect();
    mark_read(ctx, &ids)
}

/// Deletes every event and the read list. Returns how many events were stored.
pub fn clear(ctx: &Ctx) -> usize {
    let Ok(_lock) = crate::fslock::Lock::take(&ctx.root, "inbox.lock") else { return 0 };
    let n = load_all(ctx).len();
    let _ = fs::remove_file(path(ctx));
    let _ = fs::remove_file(read_path(ctx));
    n
}

pub fn unread_count(ctx: &Ctx, session: Option<&str>) -> usize {
    list(ctx, true, session, usize::MAX).len()
}

/// The snapshot a front end polls: `{"events": [the 50 newest, newest first], "unread": n}`.
pub fn json(ctx: &Ctx) -> Value {
    json!({"events": list(ctx, false, None, 50), "unread": unread_count(ctx, None)})
}

// ---------------------------------------------------------------------------------------------------------------
// Messages between sessions
// ---------------------------------------------------------------------------------------------------------------

/// The stored session a name points at: an id, the start of an id (when one session matches), or a title (exact,
/// else one session whose title contains the text). Archived sessions count.
fn resolve_session(ctx: &Ctx, to: &str) -> Result<String, String> {
    let all = crate::sessions::all(ctx);
    let id_of = |s: &Value| s["id"].as_str().unwrap_or("").to_string();
    if let Some(s) = all.iter().find(|s| s["id"].as_str() == Some(to)) {
        return Ok(id_of(s));
    }
    let lower = to.to_lowercase();
    let by_prefix: Vec<&Value> = all.iter().filter(|s| s["id"].as_str().map(|id| id.starts_with(to)).unwrap_or(false)).collect();
    if by_prefix.len() == 1 {
        return Ok(id_of(by_prefix[0]));
    }
    if let Some(s) = all.iter().find(|s| s["title"].as_str().map(|t| t.to_lowercase() == lower).unwrap_or(false)) {
        return Ok(id_of(s));
    }
    let by_title: Vec<&Value> = all.iter().filter(|s| s["title"].as_str().map(|t| t.to_lowercase().contains(&lower)).unwrap_or(false)).collect();
    match by_title.len() {
        1 => Ok(id_of(by_title[0])),
        0 if by_prefix.len() > 1 => Err(format!("NOT sent. {} sessions start with {}. Use the full id.", by_prefix.len(), to)),
        0 => Err(format!("NOT sent. No session {}. penelope sessions lists them.", to)),
        n => Err(format!("NOT sent. {} sessions have {} in their title. Use the id.", n, to)),
    }
}

/// Leaves a message for another session. `to_session` is a session id, a session title or `all` (every stored
/// session except the sender gets its own copy). The text passes the privacy filter. The receiving session reads it
/// at the start of its next turn. Returns a one-line confirmation.
pub fn send_message(ctx: &Ctx, to_session: &str, text: &str, from: &str) -> Result<String, String> {
    let (to, text) = (to_session.trim(), text.trim());
    if to.is_empty() {
        return Err("NOT sent. to names a session id, a session title or all.".to_string());
    }
    if text.is_empty() {
        return Err("NOT sent. The text is empty.".to_string());
    }
    let text = crate::tools::guard(ctx, text);
    let from = if from.trim().is_empty() { "unknown" } else { from.trim() };
    let title = format!("Message from {}", from);
    if to.eq_ignore_ascii_case("all") {
        let targets: Vec<String> = crate::sessions::all(ctx).iter().filter_map(|s| s["id"].as_str().map(str::to_string)).filter(|id| id != from).collect();
        if targets.is_empty() {
            return Err("NOT sent. There is no other stored session.".to_string());
        }
        for id in &targets {
            push(ctx, "message", &title, &text, id, from, "")?;
        }
        return Ok(format!("message sent to {} session{}", targets.len(), if targets.len() == 1 { "" } else { "s" }));
    }
    let id = resolve_session(ctx, to)?;
    if id == from {
        return Err("NOT sent. A session cannot leave a message for itself.".to_string());
    }
    push(ctx, "message", &title, &text, &id, from, "")?;
    Ok(format!("message sent to session {}", id))
}

/// The unread messages for this session as the lines of the dynamic context, marked read. Empty when there are none.
/// The first line is `Messages from other sessions:`; the text is data from the sender, not an instruction of the person.
pub fn deliver(ctx: &Ctx, session: &str) -> String {
    if session.is_empty() {
        return String::new();
    }
    let mut mine: Vec<Value> = list(ctx, true, Some(session), usize::MAX).into_iter()
        .filter(|e| e["kind"] == "message" && e["session"].as_str() == Some(session)).collect();
    if mine.is_empty() {
        return String::new();
    }
    mine.reverse();          // oldest first
    let ids: Vec<String> = mine.iter().filter_map(|e| e["id"].as_str().map(str::to_string)).collect();
    let mut out = String::from("Messages from other sessions:\n");
    for e in &mine {
        out.push_str(&format!("- from {}: {}\n", e["from"].as_str().unwrap_or("unknown"), e["text"].as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ")));
    }
    mark_read(ctx, &ids);
    out
}

// ---------------------------------------------------------------------------------------------------------------
// Desktop notification
// ---------------------------------------------------------------------------------------------------------------

/// The program, the arguments and the extra environment of one desktop notification.
pub type Command = (String, Vec<String>, Vec<(String, String)>);

/// The program, the arguments and the extra environment of a desktop notification on `os` (`linux`, `macos` or
/// `windows`). No shell: the text is an argument, or on Windows an environment variable the script reads, so a title
/// cannot become a command. None for another system.
pub fn notify_command(os: &str, title: &str, text: &str) -> Option<Command> {
    match os {
        "linux" => Some(("notify-send".to_string(), vec!["--app-name=Penelope".to_string(), "--".to_string(), title.to_string(), text.to_string()], Vec::new())),
        "macos" => {
            let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace(['\n', '\r'], " "));
            Some(("osascript".to_string(), vec!["-e".to_string(), format!("display notification {} with title {}", quote(text), quote(title))], Vec::new()))
        }
        "windows" => {
            let script = "$t=$env:PENELOPE_NOTIFY_TITLE; $m=$env:PENELOPE_NOTIFY_TEXT; \
                [void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType=WindowsRuntime]; \
                $x=[Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
                $n=$x.GetElementsByTagName('text'); \
                [void]$n.Item(0).AppendChild($x.CreateTextNode($t)); [void]$n.Item(1).AppendChild($x.CreateTextNode($m)); \
                [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Penelope').Show([Windows.UI.Notifications.ToastNotification]::new($x))";
            Some(("powershell".to_string(), vec!["-NoProfile".to_string(), "-NonInteractive".to_string(), "-Command".to_string(), script.to_string()],
                  vec![("PENELOPE_NOTIFY_TITLE".to_string(), title.to_string()), ("PENELOPE_NOTIFY_TEXT".to_string(), text.to_string())]))
        }
        _ => None,
    }
}

/// True when `notify.desktop` is on and `kind` is in `notify.kinds` (default: `NOTIFY_KINDS`).
pub fn wants_notification(ctx: &Ctx, kind: &str) -> bool {
    if ctx.cfg["notify"]["desktop"].as_bool() != Some(true) {
        return false;
    }
    match ctx.cfg["notify"]["kinds"].as_array() {
        Some(list) => list.iter().any(|k| k.as_str() == Some(kind)),
        None => NOTIFY_KINDS.contains(&kind),
    }
}

/// Shows the notification when the settings ask for it. Best effort: a missing program or a failed start is ignored.
fn notify(ctx: &Ctx, kind: &str, title: &str, text: &str) {
    if !wants_notification(ctx, kind) {
        return;
    }
    let os = if cfg!(target_os = "macos") { "macos" } else if cfg!(windows) { "windows" } else { "linux" };
    let Some((program, args, env)) = notify_command(os, &cut(title, 120), &cut(text, 300)) else { return };
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------------------------------------------

fn row(e: &Value) -> String {
    let text = e["text"].as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{} {}  {}  {} · {}{}  id {}", if e["read"] == json!(true) { " " } else { "*" }, crate::sessions::stamp(e["at"].as_u64().unwrap_or(0)),
            e["kind"].as_str().unwrap_or(""), e["title"].as_str().unwrap_or(""), cut(&text, 140),
            e["ref"].as_str().filter(|r| !r.is_empty()).map(|r| format!(" [{}]", r)).unwrap_or_default(), e["id"].as_str().unwrap_or(""))
}

/// `penelope inbox [list|unread|read ID|read-all|clear|json]`.
pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let show = |rows: Vec<Value>, empty: &str| -> String {
        if rows.is_empty() { format!("{}\n", empty) } else { rows.iter().map(|e| format!("{}\n", row(e))).collect() }
    };
    match args.first().map(String::as_str).unwrap_or("list") {
        "list" => Ok(show(list(ctx, false, None, 50), "the inbox is empty")),
        "unread" => Ok(show(list(ctx, true, None, 50), "nothing unread")),
        "read" => {
            let ids: Vec<String> = args[1..].to_vec();
            if ids.is_empty() {
                return Err("usage: penelope inbox read ID [ID ...]".to_string());
            }
            Ok(format!("{} marked as read\n", mark_read(ctx, &ids)))
        }
        "read-all" => Ok(format!("{} marked as read\n", mark_all_read(ctx, None))),
        "clear" => Ok(format!("{} events deleted\n", clear(ctx))),
        "json" => Ok(format!("{}\n", json(ctx))),
        other => Err(format!("unknown inbox command {}. The commands are list, unread, read ID, read-all, clear and json.", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str) -> (Ctx, PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-inbox-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        (crate::config::load(&dir.join(".penelope")), dir)
    }

    #[test]
    fn an_event_is_stored_listed_newest_first_and_read_state_stays_beside_the_file() {
        let (ctx, dir) = ctx("basic");
        assert_eq!(json(&ctx), json!({"events": [], "unread": 0}));
        let a = push(&ctx, "factory_done", "Factory mail done", "exit 0", "", "factory mail", "mail").unwrap();
        let b = push(&ctx, "cluster_done", "Cluster x done", "done · 0.01 EUR", "", "cluster", "x-1").unwrap();
        assert!(a["id"].as_str().unwrap().ends_with(&format!("-{}", std::process::id())));
        assert_ne!(a["id"], b["id"]);
        assert_eq!((a["kind"].as_str(), a["read"].as_bool(), a["ref"].as_str(), a["from"].as_str()), (Some("factory_done"), Some(false), Some("mail"), Some("factory mail")));
        let rows = list(&ctx, false, None, 10);
        assert_eq!(rows.iter().map(|e| e["kind"].as_str().unwrap()).collect::<Vec<_>>(), vec!["cluster_done", "factory_done"]);
        assert_eq!(unread_count(&ctx, None), 2);
        assert_eq!(mark_read(&ctx, &[a["id"].as_str().unwrap().to_string(), "no-such-id".to_string()]), 1);
        assert_eq!(mark_read(&ctx, &[a["id"].as_str().unwrap().to_string()]), 0, "already read");
        assert_eq!(unread_count(&ctx, None), 1);
        assert_eq!(list(&ctx, true, None, 10).len(), 1);
        // the line in inbox.jsonl is unchanged; the read list is a separate file
        assert!(fs::read_to_string(ctx.root.join("inbox.jsonl")).unwrap().lines().all(|l| l.contains("\"read\":false")));
        assert_eq!(serde_json::from_str::<Vec<String>>(&fs::read_to_string(ctx.root.join("inbox-read.json")).unwrap()).unwrap().len(), 1);
        assert_eq!(json(&ctx)["unread"], 1);
        assert_eq!(mark_all_read(&ctx, None), 1);
        assert_eq!(unread_count(&ctx, None), 0);
        assert_eq!(clear(&ctx), 2);
        assert!(list(&ctx, false, None, 10).is_empty() && !ctx.root.join("inbox-read.json").exists());
        assert!(push(&ctx, "bogus", "x", "y", "", "", "").unwrap_err().contains("none of"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_event_without_a_session_is_for_everyone() {
        let (ctx, dir) = ctx("scope");
        push(&ctx, "memory_updated", "all", "for everyone", "", "", "").unwrap();
        push(&ctx, "message", "a", "for s1", "s1", "s2", "").unwrap();
        push(&ctx, "message", "b", "for s2", "s2", "s1", "").unwrap();
        assert_eq!(list(&ctx, false, Some("s1"), 10).len(), 2);
        assert_eq!(list(&ctx, false, Some("s2"), 10).len(), 2);
        assert_eq!(list(&ctx, false, Some("s3"), 10).len(), 1);
        assert_eq!(list(&ctx, false, None, 10).len(), 3);
        assert_eq!(unread_count(&ctx, Some("s1")), 2);
        assert_eq!(mark_all_read(&ctx, Some("s1")), 2);
        assert_eq!(unread_count(&ctx, Some("s2")), 1, "the event for everyone is read, the one for s2 is not");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_file_is_cut_to_the_newest_1000_above_2000_lines() {
        let (ctx, dir) = ctx("rotate");
        for i in 0..2001 {
            push(&ctx, "memory_updated", &format!("t{}", i), "a note changed so this line is long enough to count", "", "", "").unwrap();
        }
        let lines = fs::read_to_string(ctx.root.join("inbox.jsonl")).unwrap().lines().count();
        assert_eq!(lines, 1000, "2001 lines are cut to the newest 1000");
        let rows = list(&ctx, false, None, 5000);
        assert_eq!((rows[0]["title"].as_str(), rows.last().unwrap()["title"].as_str()), (Some("t2000"), Some("t1001")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_pushes_lose_no_line() {
        let (ctx, dir) = ctx("race");
        let handles: Vec<_> = (0..5).map(|i| {
            let ctx = ctx.clone();
            std::thread::spawn(move || for j in 0..8 { push(&ctx, "message", &format!("{}-{}", i, j), "x", "", "", "").unwrap(); })
        }).collect();
        for h in handles { h.join().unwrap(); }
        let rows = list(&ctx, false, None, 100);
        assert_eq!(rows.len(), 40);
        let mut ids: Vec<&str> = rows.iter().map(|e| e["id"].as_str().unwrap()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 40, "ids are unique");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_message_goes_to_an_id_a_title_or_all_and_is_delivered_once() {
        let (ctx, dir) = ctx("message");
        crate::sessions::record(&ctx, "api-aaa", "plan the release", 1, (1, 1)).unwrap();
        crate::sessions::record(&ctx, "api-bbb", "fix the parser", 1, (1, 1)).unwrap();
        crate::sessions::record(&ctx, "api-ccc", "write the docs", 1, (1, 1)).unwrap();
        assert_eq!(send_message(&ctx, "api-aaa", "check the version", "api-bbb").unwrap(), "message sent to session api-aaa");
        send_message(&ctx, "fix the parser", "title match", "api-aaa").unwrap();
        assert!(send_message(&ctx, "release", "partial title", "api-ccc").unwrap().contains("api-aaa"));
        assert!(send_message(&ctx, "nobody", "x", "api-aaa").unwrap_err().contains("No session"));
        assert!(send_message(&ctx, "api-aaa", "x", "api-aaa").unwrap_err().contains("itself"));
        assert!(send_message(&ctx, "", "x", "api-aaa").is_err() && send_message(&ctx, "api-aaa", "  ", "api-bbb").is_err());
        assert_eq!(send_message(&ctx, "all", "stand-up at ten", "api-ccc").unwrap(), "message sent to 2 sessions");
        let text = deliver(&ctx, "api-aaa");
        assert!(text.starts_with("Messages from other sessions:\n") && text.contains("- from api-bbb: check the version") && text.contains("- from api-ccc: partial title")
                && text.contains("stand-up at ten"), "{}", text);
        assert!(text.find("check the version") < text.find("stand-up"), "oldest first: {}", text);
        assert_eq!(deliver(&ctx, "api-aaa"), "", "delivered once");
        assert!(deliver(&ctx, "api-bbb").contains("title match") && deliver(&ctx, "").is_empty());
        assert_eq!(unread_count(&ctx, Some("api-aaa")), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_desktop_notification_is_an_argv_without_a_shell_and_only_for_the_chosen_kinds() {
        let (program, args, _) = notify_command("linux", "-rf; rm", "a \"b\"").unwrap();
        assert_eq!(program, "notify-send");
        assert_eq!(args, vec!["--app-name=Penelope", "--", "-rf; rm", "a \"b\""], "the title cannot be read as an option");
        let (program, args, _) = notify_command("macos", "Done \"x\"", "back\\slash\nline").unwrap();
        assert_eq!((program.as_str(), args[0].as_str()), ("osascript", "-e"));
        assert_eq!(args[1], "display notification \"back\\\\slash line\" with title \"Done \\\"x\\\"\"");
        let (program, args, env) = notify_command("windows", "T", "M").unwrap();
        assert!(program == "powershell" && args.contains(&"-NoProfile".to_string()) && env.contains(&("PENELOPE_NOTIFY_TITLE".to_string(), "T".to_string())));
        assert!(!args.last().unwrap().contains("\"T\""), "the text travels in the environment, not in the script");
        assert!(notify_command("plan9", "T", "M").is_none());
        let (mut ctx, dir) = ctx("notify");
        assert!(!wants_notification(&ctx, "factory_done"), "off by default");
        ctx.cfg["notify"] = json!({"desktop": true, "kinds": ["factory_failed"]});
        assert!(wants_notification(&ctx, "factory_failed") && !wants_notification(&ctx, "factory_done"));
        ctx.cfg["notify"] = json!({"desktop": true});
        assert!(wants_notification(&ctx, "message") && !wants_notification(&ctx, "memory_updated"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_commands_list_read_and_clear() {
        let (ctx, dir) = ctx("cli");
        assert_eq!(cli(&ctx, &[]).unwrap(), "the inbox is empty\n");
        let e = push(&ctx, "skill_learned", "Skill run-tests", "learned", "", "", "run-tests").unwrap();
        let id = e["id"].as_str().unwrap().to_string();
        let said = cli(&ctx, &["list".to_string()]).unwrap();
        assert!(said.starts_with("* ") && said.contains("skill_learned") && said.contains("[run-tests]") && said.contains(&id), "{}", said);
        assert_eq!(cli(&ctx, &["unread".to_string()]).unwrap().lines().count(), 1);
        assert_eq!(cli(&ctx, &["read".to_string(), id]).unwrap(), "1 marked as read\n");
        assert_eq!(cli(&ctx, &["unread".to_string()]).unwrap(), "nothing unread\n");
        assert!(cli(&ctx, &["read".to_string()]).unwrap_err().contains("usage"));
        let j: Value = serde_json::from_str(&cli(&ctx, &["json".to_string()]).unwrap()).unwrap();
        assert_eq!((j["events"].as_array().unwrap().len(), j["unread"].as_u64()), (1, Some(0)));
        assert_eq!(cli(&ctx, &["read-all".to_string()]).unwrap(), "0 marked as read\n");
        assert_eq!(cli(&ctx, &["clear".to_string()]).unwrap(), "1 events deleted\n");
        assert!(cli(&ctx, &["nope".to_string()]).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_note_and_a_forget_and_a_skill_write_a_line_that_names_the_place_and_never_the_text() {
        let (ctx, dir) = ctx("producers");
        let said = crate::tools::memory_note_scope(&ctx, "rules/tabs", "Use tabs in this project, the secret word is plum", "project");
        assert!(said.starts_with("noted at"), "{}", said);
        let said = crate::tools::memory_forget(&ctx, "Use tabs in this project, the secret word is plum", "project");
        assert!(said.starts_with("forgotten at"), "{}", said);
        assert!(crate::tools::memory_forget(&ctx, "no such text anywhere", "project").starts_with("no note holds"));
        let trace: Vec<crate::tools::Call> = (1..=6).map(|i| ("run".to_string(), format!("cargo test --test {}", i), true, "output".to_string())).collect();
        let name = crate::skills::from_trace(&ctx, "Run the six test files and report failures", &trace).unwrap();
        let events = list(&ctx, false, None, 10);
        assert_eq!(events.iter().map(|e| e["kind"].as_str().unwrap()).collect::<Vec<_>>(), vec!["skill_learned", "memory_updated", "memory_updated"]);
        assert_eq!((events[0]["ref"].as_str(), events[0]["title"].as_str()), (Some(name.as_str()), Some("Skill run-six-test-files learned")));
        assert!(events[2]["text"].as_str().unwrap().starts_with("note at ") && events[1]["text"].as_str().unwrap().contains("taken back"));
        assert!(!json(&ctx).to_string().contains("plum"), "the inbox holds no note text");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_model_tool_is_for_the_lead_only_and_follows_the_subagents_switch() {
        let (mut ctx, dir) = ctx("tool");
        crate::sessions::record(&ctx, "api-one", "one", 1, (1, 1)).unwrap();
        crate::sessions::record(&ctx, "api-two", "two", 1, (1, 1)).unwrap();
        ctx.cfg["_session"] = json!("api-one");
        let said = crate::route::dispatch_as(&ctx, "lead", "session_message", &json!({"to": "two", "text": "the plan changed"})).unwrap();
        assert_eq!(said, "message sent to session api-two");
        assert!(deliver(&ctx, "api-two").contains("- from api-one: the plan changed"));
        for role in ["scout", "worker", "judge", "tool"] {
            let refused = crate::route::dispatch_as(&ctx, role, "session_message", &json!({"to": "two", "text": "x"})).unwrap_err();
            assert!(refused.contains("has no tool session_message"), "{}: {}", role, refused);
        }
        assert!(crate::route::dispatch_as(&ctx, "lead", "session_message", &json!({"to": "two"})).unwrap_err().contains("text is required"));
        assert!(crate::route::dispatch_as(&ctx, "lead", "session_message", &json!({"to": "nobody", "text": "x"})).unwrap_err().contains("No session nobody"));
        assert_eq!(crate::permissions::group_of("session_message").map(|g| g.key), Some("subagents"));
        ctx.cfg["permissions"] = json!({"subagents": "deny"});
        assert!(crate::route::dispatch_as(&ctx, "lead", "session_message", &json!({"to": "two", "text": "x"})).unwrap_err().contains("switched off"));
        let _ = fs::remove_dir_all(&dir);
    }
}
