//! A workflow that a chat starts runs in a process of its own. It works with the answers the person gave in that chat
//! ("Yes, for this session"), and only with those.

use penelope_core::llm::fake;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn said(text: &str) -> (u16, String) {
    (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": text}}],
                 "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).to_string())
}

fn calls(tool: &str, args: Value) -> (u16, String) {
    (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "",
        "tool_calls": [{"id": "c1", "type": "function", "function": {"name": tool, "arguments": args.to_string()}}]}}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).to_string())
}

fn model(address: &str) -> Value {
    json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "test-model", "api_key_env": ""})
}

/// Plays the person: the start of the workflow gets "Run it", every other question gets `label`.
fn person(dir: PathBuf, label: &'static str, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<Vec<String>> {
    std::thread::spawn(move || {
        let mut asked = Vec::new();
        while !stop.load(Ordering::SeqCst) {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let req = entry.path();
                let ans = req.with_extension("ans");
                if req.extension().and_then(|e| e.to_str()) != Some("req") || ans.exists() { continue; }
                let Some(v) = std::fs::read_to_string(&req).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
                let question = &v["questions"][0];
                if asked.contains(&question["question"].to_string()) { continue; }
                asked.push(question["question"].to_string());
                let start = question["options"].as_array().unwrap().iter().any(|o| o["label"] == "Run it");
                let part = req.with_extension("part");
                std::fs::write(&part, json!({"answers": [{"labels": [if start { "Run it" } else { label }]}]}).to_string()).unwrap();
                std::fs::rename(&part, &ans).unwrap();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        asked
    })
}

/// One chat turn in which the model starts the saved workflow `cards`. Its only step has the options `opts` and calls
/// `tool`. The group `subagents` is on ask, so the chat is asked for `workflow_run`. `parent` is what the process above
/// the chat denies (`PENELOPE_PERMISSIONS`). Returns the log of the run and what the step's model read back.
fn chat_starts_workflow(name: &str, label: &'static str, opts: &str, tool: (u16, String), parent: &str) -> (String, String) {
    let (chat, _) = fake::serve(vec![calls("workflow_run", json!({"name": "cards"})), said("started")]);
    let (worker, seen) = fake::serve(vec![tool, said("the step is done")]);
    let dir = std::env::temp_dir().join(format!("penelope-workflow-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (root, asks) = (dir.join(".penelope"), dir.join("asks"));
    std::fs::create_dir_all(root.join("workflows")).unwrap();
    std::fs::create_dir_all(&asks).unwrap();
    std::fs::write(root.join("workflows/cards.rhai"), format!("agent(\"do the step\", {})", opts)).unwrap();
    let config = json!({"main": model(&chat), "weak": model(&chat), "roles": {"worker": model(&worker)}, "route": "fixed",
                        "prices": {"test-model": [1.0, 2.0]}, "language": "en", "auto_learn": false, "delegate": "off", "run_policy": "all", "permissions": {"subagents": "ask"}});
    std::fs::write(root.join("config.json"), config.to_string()).unwrap();
    let ctx = penelope_core::config::load(&root);
    penelope_core::agents::save(&ctx, &penelope_core::agents::parse("$ann(role=worker)").unwrap()).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let person = person(asks.clone(), label, stop.clone());
    let out = Command::new(env!("CARGO_BIN_EXE_penelope")).args(["--root", root.to_str().unwrap(), "ask", "--json", "start the workflow cards"])
        .env("PENELOPE_ASK_DIR", &asks).env("PENELOPE_PERMISSIONS", parent).current_dir(&dir).stdin(std::process::Stdio::null()).output().unwrap();
    stop.store(true, Ordering::SeqCst);
    let asked = person.join().unwrap();
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && asked.len() == 2, "asked {:?}\n{}", asked, text);

    let log = end_of(&root.join("workflows/cards-last.log")).unwrap_or_else(|| panic!("the run did not end\n{}", text));
    let read = seen.lock().unwrap().get(1).and_then(|s| s.body["messages"].as_array()?.iter().rev().find(|m| m["role"] == "tool").map(|m| m["content"].to_string()))
        .unwrap_or_else(|| panic!("the step's model got no tool result\n{}", log));
    let _ = std::fs::remove_dir_all(&dir);
    (log, read)
}

/// The log of the run once it says how the run ended.
fn end_of(log: &Path) -> Option<String> {
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(60) {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if text.contains("workflow cards") { return Some(text); }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// `task_list` belongs to `subagents`, so the step needs the yes the chat was asked for.
fn lists_the_cards(name: &str, label: &'static str) -> (String, String) {
    chat_starts_workflow(name, label, "#{}", calls("task_list", json!({})), "{}")
}

#[test]
fn a_workflow_runs_with_the_session_yes_of_the_chat_that_started_it() {
    let (log, read) = lists_the_cards("yes", "Yes, for this session");
    assert!(log.contains("done:") && !log.contains("no approval"), "{}", log);
    assert!(!read.contains("NOT called"), "{}", read);
}

#[test]
fn a_workflow_gets_no_yes_the_person_gave_for_one_call_only() {
    let (log, read) = lists_the_cards("once", "Yes, this time");
    assert!(log.contains("no approval") && log.contains("task_list"), "{}", log);
    assert!(read.contains("NOT called"), "{}", read);
}

/// A stored agent is a chat of its own. A Penelope program in its shell must not find the chat of the run.
#[cfg(unix)]
#[test]
fn a_stored_agent_in_a_workflow_does_not_hand_the_chat_to_its_shell() {
    let tool = calls("run", json!({"command": "printenv PENELOPE_GRANT_SESSION"}));
    let (log, read) = chat_starts_workflow("agent-shell", "Yes, for this session", "#{agent: \"ann\"}", tool, "{}");
    assert!(log.contains("done:"), "{}", log);
    assert!(read.contains("agent-ann") && !read.contains("api-"), "the agent names itself: {}", read);
}

/// `read` belongs to no group, so only its own field under `tools` can deny it.
#[test]
fn a_tool_the_parent_process_denies_stays_denied_in_the_workflow() {
    let tool = calls("read", json!({"path": "asks"}));
    let (_, read) = chat_starts_workflow("denied", "Yes, for this session", "#{}", tool, r#"{"web": "deny", "tools": {"read": "deny"}}"#);
    assert!(read.contains("switched off"), "{}", read);
}
