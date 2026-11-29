//! `penelope ask` through the real binary against a local fake endpoint: exit codes, piped stdin, and going on with a session.

use penelope_core::llm::fake;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn project(name: &str, address: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-ask-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".penelope")).unwrap();
    let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "gpt-x", "api_key_env": "PENELOPE_ASK_CLI_KEY"});
    let config = json!({"main": model, "weak": model, "route": "fixed", "prices": {"gpt-x": [3.0, 15.0]}, "eur_per_usd": 1.0});
    std::fs::write(d.join(".penelope/config.json"), config.to_string()).unwrap();
    d.canonicalize().unwrap()
}

fn run(dir: &PathBuf, args: &[&str], stdin: &[u8]) -> (i32, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_penelope"))
        .args(["--root", dir.join(".penelope").to_str().unwrap()]).args(args)
        .env("PENELOPE_ASK_CLI_KEY", "test-key-ask-cli-0123456789")
        .current_dir(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin);
    let out = child.wait_with_output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
}

fn reply(text: &str, tokens_in: u64) -> (u16, String) {
    (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": text}}],
                 "usage": {"prompt_tokens": tokens_in, "completion_tokens": 5}}).to_string())
}

fn result_event(out: &str) -> Value {
    out.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|v| v["event"] == "result").unwrap_or_else(|| panic!("no result event: {}", out))
}

#[test]
fn a_failing_model_makes_ask_exit_1_in_both_forms() {
    let (address, _seen) = fake::serve(vec![(400, "{\"error\": \"bad request\"}".to_string()), (400, "{\"error\": \"bad request\"}".to_string())]);
    let dir = project("fail", &address);
    let (code, out, err) = run(&dir, &["ask", "hello there"], b"");
    assert_eq!(code, 1, "{} {}", out, err);
    assert!(!err.is_empty(), "the error is told on stderr");
    let (code, out, _) = run(&dir, &["ask", "--json", "hello there"], b"");
    assert_eq!(code, 1, "{}", out);
    assert!(out.contains("\"event\":\"error\""), "{}", out);
}

#[test]
fn a_failing_tool_call_and_a_failing_memory_export_exit_1() {
    let (address, _seen) = fake::serve(vec![]);
    let dir = project("tools", &address);
    let (code, _, err) = run(&dir, &["tool", "call", "nosuchtool", "{}"], b"");
    assert_eq!(code, 1, "{}", err);
    assert!(!err.is_empty());
    let (code, _, err) = run(&dir, &["memory", "export", "--format", "nosuchformat"], b"");
    assert_eq!(code, 1, "{}", err);
    let (code, _, err) = run(&dir, &["memory", "bogus"], b"");
    assert_eq!(code, 2, "{}", err);
}

#[test]
fn piped_text_joins_the_prompt_as_a_fenced_block_and_the_result_names_session_and_cost() {
    let (address, seen) = fake::serve(vec![reply("first answer", 1_000_000)]);
    let dir = project("stdin", &address);
    let (code, out, err) = run(&dir, &["ask", "--json", "summarize this"], b"line one\nline ```two```\n");
    assert_eq!(code, 0, "{} {}", out, err);
    let result = result_event(&out);
    assert_eq!(result["text"], "first answer");
    assert!(result["session"].as_str().map(|s| !s.is_empty()).unwrap_or(false), "{}", result);
    assert!(result["cost_eur"].as_f64().unwrap() > 2.9 && result["priced"] == true, "{}", result);
    let seen = seen.lock().unwrap();
    let user = seen[0].body["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap()["content"].as_str().unwrap().to_string();
    assert!(user.starts_with("summarize this\n\n````\nline one\nline ```two```\n````"), "the fence must be longer than the backticks inside: {:?}", user);
}

#[test]
fn continue_and_resume_go_on_with_a_stored_session() {
    let (address, seen) = fake::serve(vec![reply("first answer", 10), reply("second answer", 20), reply("third answer", 30)]);
    let dir = project("resume", &address);
    let (code, out, err) = run(&dir, &["ask", "--json", "my first question"], b"");
    assert_eq!(code, 0, "{} {}", out, err);
    let session = result_event(&out)["session"].as_str().unwrap().to_string();
    let (code, out, err) = run(&dir, &["ask", "--json", "--continue", "my second question"], b"");
    assert_eq!(code, 0, "{} {}", out, err);
    assert_eq!(result_event(&out)["session"], session.as_str());
    let (code, out, err) = run(&dir, &["ask", "--json", "--resume", &session, "my third question"], b"");
    assert_eq!(code, 0, "{} {}", out, err);
    let seen = seen.lock().unwrap();
    let second = seen[1].body["messages"].to_string();
    assert!(second.contains("my first question") && second.contains("first answer") && second.contains("my second question"), "{}", second);
    let third = seen[2].body["messages"].to_string();
    assert!(third.contains("my second question") && third.contains("second answer") && third.contains("my third question"), "{}", third);
    drop(seen);
    // usage errors
    for args in [&["ask", "--resume"][..], &["ask", "--continue", "--resume", "x", "text"], &["ask", "--resume", "nosuchsession", "text"]] {
        let (code, _, err) = run(&dir, args, b"");
        assert_eq!(code, 2, "{:?} {}", args, err);
    }
    let empty = project("resume-none", &address);
    let (code, _, err) = run(&empty, &["ask", "--continue", "text"], b"");
    assert_eq!(code, 2, "{}", err);
    assert!(err.contains("no session to continue"), "{}", err);
}
