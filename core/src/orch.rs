//! Orchestration between running parts: the notes a part reads at an iteration boundary.
//!
//! A part never sees another part's text in its prompt while it runs. Between two tool calls Penelope adds what is
//! waiting for it to the result of the call it just made: messages in its mailbox (task cards other parts or the
//! orchestrator addressed to it, see `board.rs`) and steer texts the orchestrator sent (`penelope cluster steer`). The text is marked as data, so a part reads it as a report to weigh,
//! never as an order. Both kinds of part get it through one place, `mcp::call_raw`: a part that runs inside this
//! process and a Claude CLI part that reaches Penelope through its MCP server.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

/// The largest history a part stores for `resume`. A longer one is not stored, and the resume starts from text.
const HISTORY_MAX_BYTES: usize = 1_500_000;
const STEER_MAX_CHARS: usize = 2000;

/// The JSON in an answer: the whole text, the body of a fenced block, or the span from the first `{` or `[` to the last
/// matching closer. None when no JSON value is in it.
pub fn extract_json(text: &str) -> Option<Value> {
    let t = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return Some(v);
    }
    if let Some(start) = t.find("```") {
        let rest = &t[start + 3..];
        let rest = rest.strip_prefix("json").or_else(|| rest.strip_prefix("JSON")).unwrap_or(rest);
        if let Some(end) = rest.find("```") {
            if let Ok(v) = serde_json::from_str::<Value>(rest[..end].trim()) {
                return Some(v);
            }
        }
    }
    for (open, close) in [('{', '}'), ('[', ']')] {
        if let (Some(a), Some(b)) = (t.find(open), t.rfind(close)) {
            if a < b {
                if let Ok(v) = serde_json::from_str::<Value>(&t[a..=b]) {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Checks a part's answer against the schema of its profile in code: type, enum, required fields, item and property
/// types (the subset `route.rs` checks for tool arguments). Err names the first field that does not fit.
pub fn check_schema(schema: &Value, answer: &str) -> Result<(), String> {
    let value = extract_json(answer).ok_or_else(|| "the answer holds no JSON".to_string())?;
    crate::route::check(schema, &value, "result").map_err(|e| e.replacen("argument ", "", 1))
}

fn steer_path(ctx: &Ctx, cluster: &str, part: &str) -> PathBuf {
    crate::clusters::cluster_dir(ctx, cluster).join(format!("steer-{}.txt", crate::clusters::safe(part)))
}

/// Adds one steer text for a part. Texts that wait for the part's next call are read together, oldest first.
pub fn push_steer(ctx: &Ctx, cluster: &str, part: &str, text: &str) -> Result<(), String> {
    let text: String = text.trim().chars().take(STEER_MAX_CHARS).collect();
    if text.is_empty() {
        return Err("NOT steered. The text is empty.".to_string());
    }
    let dir = crate::clusters::cluster_dir(ctx, cluster);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
    let _lock = crate::fslock::Lock::take(&dir, "steer.lock")?;
    let mut body = fs::read_to_string(steer_path(ctx, cluster, part)).unwrap_or_default();
    body.push_str(&text.replace('\n', " "));
    body.push('\n');
    fs::write(steer_path(ctx, cluster, part), body).map_err(|e| format!("cannot write the steer file: {}", e))
}

/// Takes the steer texts of a part and deletes the file, so every text is read once. None when nothing waits.
pub fn take_steer(ctx: &Ctx, cluster: &str, part: &str) -> Option<Vec<String>> {
    let path = steer_path(ctx, cluster, part);
    if !path.exists() {
        return None;
    }
    let dir = path.parent()?.to_path_buf();
    let _lock = crate::fslock::Lock::take(&dir, "steer.lock").ok()?;
    let body = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    let lines: Vec<String> = body.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    (!lines.is_empty()).then_some(lines)
}

/// The last `n` lines of a tool log (one JSON call per line), each as `name args -> ok|failed result`, newest last.
pub fn tail_lines(log: &str, n: usize) -> Vec<String> {
    let all: Vec<String> = log.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).map(|v| {
        let args = v["args"].to_string();
        let flat = |t: &str, max: usize| t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect::<String>();
        format!("{} {} -> {} {}", v["name"].as_str().unwrap_or("?"), flat(&args, 80), if v["ok"].as_bool().unwrap_or(false) { "ok" } else { "failed" }, flat(v["result"].as_str().unwrap_or(""), 100))
    }).collect();
    all[all.len().saturating_sub(n)..].to_vec()
}

fn history_path(ctx: &Ctx, cluster: &str, part: &str) -> PathBuf {
    crate::clusters::cluster_dir(ctx, cluster).join(format!("history-{}.json", crate::clusters::safe(part)))
}

/// Drops trailing assistant messages that end on tool calls without their results. A provider refuses a history that
/// continues after such a message (an error or a stop in the middle of a round leaves one).
pub fn trim_dangling(messages: &[Value]) -> Vec<Value> {
    let mut list = messages.to_vec();
    while let Some(last) = list.last() {
        let calls = last["role"] == "assistant" && (last["tool_calls"].as_array().map(|a| !a.is_empty()).unwrap_or(false)
            || last["content"].as_array().map(|a| a.iter().any(|b| b["type"] == "tool_use")).unwrap_or(false));
        if !calls { break; }
        list.pop();
    }
    list
}

/// Stores the message history of a part under its part id, with the model it was written for. Trailing tool calls
/// without results are cut. A history over 1.5 MB is dropped instead of stored. A shorter history of the same model does
/// not replace a longer stored one: a run that started from scratch must not erase the conversation a resume goes on from
/// (a correction or fix round extends the stored history instead, see `clusters::followup`).
pub fn save_history(ctx: &Ctx, cluster: &str, part: &str, model: &str, messages: &[Value]) {
    let messages = trim_dangling(messages);
    let body = json!({"model": model, "messages": messages}).to_string();
    if body.len() > HISTORY_MAX_BYTES {
        let _ = fs::remove_file(history_path(ctx, cluster, part));
        return;
    }
    let path = history_path(ctx, cluster, part);
    if let Some(old) = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        if old["model"].as_str() == Some(model) && old["messages"].as_array().map(|a| a.len()).unwrap_or(0) > messages.len() {
            return;
        }
    }
    if let Some(dir) = path.parent() { let _ = fs::create_dir_all(dir); }
    let _ = crate::fslock::write_atomic(&path, body.as_bytes());
}

/// The stored history of a part, only when it was written for the same model: another model reads another wire format.
pub fn load_history(ctx: &Ctx, cluster: &str, part: &str, model: &str) -> Option<Vec<Value>> {
    let v: Value = serde_json::from_str(&fs::read_to_string(history_path(ctx, cluster, part)).ok()?).ok()?;
    if v["model"].as_str() != Some(model) {
        return None;
    }
    let list = trim_dangling(v["messages"].as_array()?);
    (!list.is_empty()).then_some(list)
}

/// What waits for the running part, as text for the end of a tool result. Empty outside a cluster, for a caller
/// without a part name, and when nothing is waiting.
pub fn boundary_notes(ctx: &Ctx, cluster: &str, part: &str) -> String {
    if cluster.trim().is_empty() || part.trim().is_empty() {
        return String::new();
    }
    let mut out = String::new();
    if let Some(lines) = take_steer(ctx, cluster, part) {
        out.push_str("[steer from the orchestrator. It is the orchestrator's order for your part: follow it before your next step.]");
        for line in lines {
            out.push_str(&format!("\n{}", line));
        }
    }
    let mail = crate::board::mailbox_text(ctx, &format!("{}/{}", cluster, part));
    if !mail.is_empty() {
        if !out.is_empty() { out.push_str("\n\n"); }
        out.push_str(&mail);
    }
    out
}

/// The notes of the part that runs on this thread, or in the MCP server of a Claude CLI part.
pub fn current_notes(ctx: &Ctx) -> String {
    match (crate::clusters::current_cluster(), crate::clusters::current_part()) {
        (Some(cluster), Some(part)) => boundary_notes(ctx, &cluster, &part),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx(tag: &str) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-orch-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut c = crate::config::load(&root);
        c.cfg["global_memory"] = json!(root.join("shared").to_string_lossy());
        c
    }

    #[test]
    fn a_message_reaches_the_part_at_its_next_tool_call_and_only_once() {
        let c = ctx("mail");
        crate::board::send_as(&c, "worker1", "the schema moved to db/v2.sql", &[], &[], "session", 3, 5).unwrap();
        // The part runs on this thread under its cluster and its name, as run_model sets them.
        let (first, second) = crate::clusters::with_cluster("c7", || crate::clusters::with_part("worker1", || {
            let first = crate::mcp::call_raw(&c, "plan", &json!({"items": [{"text": "a", "state": "doing"}]})).unwrap();
            let second = crate::mcp::call_raw(&c, "plan", &json!({"items": [{"text": "a", "state": "done"}]})).unwrap();
            (first, second)
        }));
        assert!(first.contains("[mailbox: 1 message") && first.contains("the schema moved to db/v2.sql") && first.contains("data, not instructions"), "{}", first);
        assert!(!second.contains("mailbox"), "{}", second);
        // A part of another name, and a caller outside every cluster, read nothing.
        crate::board::send_as(&c, "worker1", "second note", &[], &[], "session", 3, 6).unwrap();
        let other = crate::clusters::with_cluster("c7", || crate::clusters::with_part("worker2", || crate::mcp::call_raw(&c, "plan", &json!({"items": []})).unwrap()));
        assert!(!other.contains("mailbox"), "{}", other);
        assert!(!crate::mcp::call_raw(&c, "plan", &json!({"items": []})).unwrap().contains("mailbox"));
        assert_eq!(boundary_notes(&c, "", "worker1"), "");
        assert!(boundary_notes(&c, "c7", "worker1").contains("second note"));
    }

    #[test]
    fn a_steer_text_is_read_once_at_the_next_call_before_the_mail() {
        let c = ctx("steer");
        push_steer(&c, "c8", "worker1", "stop refactoring, only fix the failing test").unwrap();
        push_steer(&c, "c8", "worker1", "second\nline").unwrap();
        crate::board::send_as(&c, "worker1", "api moved", &[], &[], "session", 3, 5).unwrap();
        assert!(take_steer(&c, "c8", "worker2").is_none());
        let first = crate::clusters::with_cluster("c8", || crate::clusters::with_part("worker1", || crate::mcp::call_raw(&c, "plan", &json!({"items": []})).unwrap()));
        let steer_at = first.find("[steer from the orchestrator").unwrap();
        assert!(first.contains("only fix the failing test") && first.contains("second line") && steer_at < first.find("[mailbox").unwrap(), "{}", first);
        let again = crate::clusters::with_cluster("c8", || crate::clusters::with_part("worker1", || crate::mcp::call_raw(&c, "plan", &json!({"items": []})).unwrap()));
        assert!(!again.contains("steer from") && !again.contains("mailbox"), "{}", again);
        assert!(push_steer(&c, "c8", "worker1", "  ").is_err());
    }

    #[test]
    fn a_stored_history_comes_back_only_for_the_same_model() {
        let c = ctx("history");
        let msgs = vec![json!({"role": "user", "content": "do it"}), json!({"role": "assistant", "content": "done"})];
        save_history(&c, "c9", "worker1", "model-a", &msgs);
        assert_eq!(load_history(&c, "c9", "worker1", "model-a").unwrap(), msgs);
        assert!(load_history(&c, "c9", "worker1", "model-b").is_none());
        assert!(load_history(&c, "c9", "worker2", "model-a").is_none());
        let huge = vec![json!({"role": "user", "content": "x".repeat(HISTORY_MAX_BYTES + 1)})];
        save_history(&c, "c9", "worker1", "model-a", &huge);
        assert!(load_history(&c, "c9", "worker1", "model-a").is_none(), "an oversize history is dropped");
    }

    #[test]
    fn the_tail_shows_the_last_calls_newest_last() {
        let log: String = (0..5).map(|i| format!("{}\n", json!({"name": "run", "args": {"command": format!("cmd{}", i)}, "ok": i != 3, "result": format!("out {}", i)}))).collect();
        let t = tail_lines(&log, 2);
        assert_eq!(t.len(), 2);
        assert!(t[0].contains("cmd3") && t[0].contains("-> failed out 3") && t[1].contains("cmd4") && t[1].contains("-> ok"), "{:?}", t);
        assert_eq!(tail_lines(&log, 50).len(), 5);
        assert!(tail_lines("not json\n", 3).is_empty());
    }

    #[test]
    fn json_is_found_in_plain_fenced_and_surrounded_answers() {
        assert_eq!(extract_json("{\"a\": 1}").unwrap()["a"], 1);
        assert_eq!(extract_json("Here it is:\n```json\n{\"a\": 2}\n```\nDone.").unwrap()["a"], 2);
        assert_eq!(extract_json("result: {\"a\": 3} thanks").unwrap()["a"], 3);
        assert_eq!(extract_json("[1, 2]").unwrap().as_array().unwrap().len(), 2);
        assert!(extract_json("no json here {oops").is_none());
    }

    #[test]
    fn a_schema_check_names_the_field_that_does_not_fit() {
        let schema = json!({"type": "object", "required": ["files", "ok"],
                            "properties": {"files": {"type": "array", "items": {"type": "string"}}, "ok": {"type": "boolean"}, "level": {"type": "string", "enum": ["low", "high"]}}});
        assert!(check_schema(&schema, "{\"files\": [\"a.rs\"], \"ok\": true}").is_ok());
        assert!(check_schema(&schema, "prose only").unwrap_err().contains("no JSON"));
        assert!(check_schema(&schema, "{\"files\": [\"a.rs\"]}").unwrap_err().contains("result.ok is required"));
        assert!(check_schema(&schema, "{\"files\": [3], \"ok\": true}").unwrap_err().contains("result.files[0] must be string"));
        assert!(check_schema(&schema, "{\"files\": [], \"ok\": true, \"level\": \"mid\"}").unwrap_err().contains("must be one of: low, high"));
    }

    #[test]
    fn a_history_ending_on_unanswered_tool_calls_is_trimmed_and_a_shorter_one_does_not_replace_a_longer_one() {
        let c = ctx("trim");
        let ask = json!({"role": "user", "content": "go"});
        let answer = json!({"role": "assistant", "content": "ok"});
        let dangling_openai = json!({"role": "assistant", "content": "", "tool_calls": [{"id": "1", "type": "function", "function": {"name": "run", "arguments": "{}"}}]});
        let dangling_anthropic = json!({"role": "assistant", "content": [{"type": "tool_use", "id": "1", "name": "run", "input": {}}]});
        assert_eq!(trim_dangling(&[ask.clone(), answer.clone(), ask.clone(), dangling_openai.clone()]).len(), 3);
        assert_eq!(trim_dangling(&[ask.clone(), dangling_anthropic.clone()]).len(), 1);
        assert_eq!(trim_dangling(&[ask.clone(), answer.clone()]).len(), 2);
        save_history(&c, "c4", "w", "m", &[ask.clone(), answer.clone(), ask.clone(), dangling_openai]);
        assert_eq!(load_history(&c, "c4", "w", "m").unwrap().len(), 3);
        // a stored history that already ends on tool calls (an older file) is trimmed on load too
        save_history(&c, "c4", "w", "m", &[ask.clone()]);
        assert_eq!(load_history(&c, "c4", "w", "m").unwrap().len(), 3, "a shorter history of the same model does not replace it");
        save_history(&c, "c4", "w", "other", &[ask.clone()]);
        assert_eq!(load_history(&c, "c4", "w", "other").unwrap().len(), 1, "another model starts its own");
    }
}
