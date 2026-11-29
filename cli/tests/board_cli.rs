//! The whiteboard through the real binary: the tools over MCP, the index, a dry run, a consolidation and a wipe.

use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn project(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-board-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".penelope")).unwrap();
    // The board is off by default since the handoff measurement of 29.11.2026; this project switches it on.
    std::fs::write(d.join(".penelope/config.json"), r#"{"board": {"enabled": true}}"#).unwrap();
    d.canonicalize().unwrap()
}

fn run(dir: &PathBuf, env: &[(&str, &str)], args: &[&str], stdin: &str) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_penelope"));
    cmd.args(["--root", dir.join(".penelope").to_str().unwrap()]).args(args).current_dir(dir)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // The shared memory of this test stays inside the project folder.
    cmd.env("HOME", dir);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
}

fn call(id: u32, name: &str, args: Value) -> String {
    format!("{}\n", serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}}))
}

fn text_of(out: &str, id: u64) -> String {
    out.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|v| v["id"] == id)
        .and_then(|v| v["result"]["content"][0]["text"].as_str().map(String::from)).unwrap_or_default()
}

#[test]
fn the_board_tools_the_index_and_the_commands_work_through_the_binary() {
    let dir = project("flow");
    let cluster = [("PENELOPE_CLUSTER", "c1-1"), ("PENELOPE_PART", "plan")];
    let input = [call(1, "board_write", serde_json::json!({"kind": "decision", "text": "keep the board in one jsonl file", "refs": ["docs/WHITEBOARD.md:25"]})),
                 call(2, "board_write", serde_json::json!({"kind": "question", "text": "who consolidates at startup"})),
                 call(3, "board_write", serde_json::json!({"kind": "fact", "text": "x".repeat(401)}))].concat();
    let (code, out, err) = run(&dir, &cluster, &["mcp"], &input);
    assert_eq!(code, 0, "{} {}", out, err);
    assert!(text_of(&out, 1).starts_with("written b-"), "{}", out);
    assert!(out.contains("limit is 400"), "{}", out);

    let (code, index, _) = run(&dir, &[], &["board"], "");
    assert_eq!(code, 0);
    assert!(index.starts_with("Whiteboard: 2 entries, 0 pinned") && index.contains("keep the board in one jsonl file") && index.contains("@plan"), "{}", index);
    let id = index.lines().nth(1).and_then(|l| l.split_whitespace().next()).unwrap().trim_start_matches('*').to_string();
    let (_, shown, _) = run(&dir, &[], &["board", "show", &id], "");
    assert!(shown.contains("who consolidates") && shown.contains("readers: none"), "{}", shown);
    assert_eq!(run(&dir, &[], &["board", "show", "b-0-0"], "").0, 2);

    let (_, dry, _) = run(&dir, &[], &["board", "consolidate", "--dry-run"], "");
    assert!(dry.starts_with("would move 1 of 2 entries") && dry.contains("question"), "{}", dry);
    assert!(dir.join(".penelope/board/board.jsonl").exists(), "a dry run keeps the board");

    let (code, done, _) = run(&dir, &[], &["board", "consolidate"], "");
    assert_eq!(code, 0, "{}", done);
    assert!(done.starts_with("moved 1 of 2") && done.contains(".jsonl.gz"), "{}", done);
    assert!(!dir.join(".penelope/board/board.jsonl").exists());
    let (_, memory, _) = run(&dir, &[], &["memory", "go", "who consolidates at startup"], "");
    assert!(memory.contains("[question] who consolidates at startup") && memory.contains("L1"), "{}", memory);

    let (_, empty, _) = run(&dir, &[], &["board"], "");
    assert!(empty.starts_with("Whiteboard: 0 entries"), "{}", empty);
    run(&dir, &cluster, &["mcp"], &call(1, "board_write", serde_json::json!({"kind": "fact", "text": "to be wiped"})));
    let (_, declined, _) = run(&dir, &[], &["board", "wipe"], "n\n");
    assert!(declined.contains("nothing deleted"), "{}", declined);
    let (_, wiped, _) = run(&dir, &[], &["board", "wipe", "--yes"], "");
    assert!(wiped.contains("deleted 1 entries"), "{}", wiped);
    assert_eq!(run(&dir, &[], &["board", "nope"], "").0, 2);
    let _ = std::fs::remove_dir_all(&dir);
}
