//! Agents and teams through the real binary: the team commands, and the new tools over MCP as a session sees them.

use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn project(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-teams-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".penelope")).unwrap();
    // No background wake: a message waits, so the test starts no model.
    std::fs::write(d.join(".penelope/config.json"), r#"{"agents": {"wake": false}}"#).unwrap();
    d.canonicalize().unwrap()
}

fn run(dir: &PathBuf, args: &[&str], stdin: &str) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_penelope"));
    cmd.args(["--root", dir.join(".penelope").to_str().unwrap()]).args(args).current_dir(dir)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.env("LC_ALL", "de_DE.UTF-8").env("HOME", dir).env_remove("PENELOPE_ACTOR").env_remove("PENELOPE_FACTORY_RUN").env_remove("PENELOPE_SESSION");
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

fn store(dir: &PathBuf, names: &[&str]) {
    for n in names {
        // a call without a goal stores the agent; the run says it needs a goal for a plan and points to the chat
        let (_, _, err) = run(dir, &["orchestrate", &format!("${}(role=lead)", n)], "");
        assert!(err.contains("agents chat"), "{}", err);
    }
}

#[test]
fn the_team_commands_create_show_write_render_and_delete() {
    let d = project("cmds");
    store(&d, &["alice", "bob", "carol"]);
    let (code, _, err) = run(&d, &["teams", "new", "duo", "--members", "alice"], "");
    assert_eq!(code, 2);
    assert!(err.contains("at least two"), "{}", err);
    let (code, out, _) = run(&d, &["teams", "new", "duo", "--members", "alice,bob"], "");
    assert_eq!(code, 0, "{}", out);
    assert!(out.contains("team duo with alice, bob"), "{}", out);
    assert!(run(&d, &["teams", "new", "bad", "--members", "alice,nobody"], "").2.contains("No stored agent"));
    assert!(run(&d, &["teams", "add", "duo", "carol"], "").1.contains("alice, bob, carol"));
    assert!(run(&d, &["teams", "list"], "").1.contains("duo  members: alice, bob, carol  messages: 0"));
    let (code, out, _) = run(&d, &["teams", "send", "duo", "--to", "bob", "--kind", "ask", "--no-wake", "fix.parser.tests.pass"], "");
    assert_eq!(code, 0, "{}", out);
    let chat = std::fs::read_to_string(d.join(".penelope/teams/duo/chat.krk")).unwrap();
    assert!(chat.contains("|F:session-cli|R:bob|K:ask|X:fix.parser.tests.pass"), "{}", chat);
    let md = run(&d, &["teams", "log", "duo"], "").1;
    assert!(md.contains("session-cli → bob · Frage · Fix parser tests pass."), "{}", md);
    assert_eq!(std::fs::read_to_string(d.join(".penelope/teams/duo/chat.md")).unwrap(), md);
    // an unreadable line is marked; translate says what it costs and does nothing without --yes
    run(&d, &["teams", "send", "duo", "--to", "bob", "--no-wake", "t7x9q2k8m4zz"], "");
    assert!(run(&d, &["teams", "log", "duo"], "").1.contains("⚠ nicht lesbar, Rohtext: `t7x9q2k8m4zz`"));
    let (_, out, _) = run(&d, &["teams", "translate", "duo"], "");
    assert!(out.contains("1 marked line(s), about") && out.contains("--yes runs it"), "{}", out);
    assert!(std::fs::read_to_string(d.join(".penelope/teams/duo/chat.md")).unwrap().contains("⚠"));
    let (_, out, _) = run(&d, &["teams", "measure"], "");
    assert!(out.starts_with("10 messages: compact"), "{}", out);
    assert!(run(&d, &["teams", "show", "duo"], "").1.contains("\"chat_krk\""));
    // removing an agent takes it out of its teams
    assert!(run(&d, &["agents", "remove", "carol"], "").1.contains("removed"));
    assert!(run(&d, &["teams", "list"], "").1.contains("members: alice, bob  "));
    assert!(run(&d, &["teams", "rm", "duo"], "").1.contains("deleted team duo"));
    assert!(run(&d, &["teams", "rm", "duo"], "").2.contains("No team"));
    assert!(run(&d, &["agents", "chat", "ghost", "hi"], "").2.contains("No stored agent"));
}

#[test]
fn a_session_over_mcp_has_the_session_tools_and_agent_create_keeps_the_toggles_off() {
    let d = project("mcp");
    store(&d, &["alice", "bob"]);
    run(&d, &["teams", "new", "duo", "--members", "alice,bob"], "");
    let mut input = String::from("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n");
    input.push_str(&call(3, "agent_create", serde_json::json!({"name": "kit", "role": "worker", "mail_access": "allow"})));
    input.push_str(&call(4, "agent_create", serde_json::json!({"name": "kit", "role": "worker", "goal": "tidy the docs", "mail_access": "ask"})));
    input.push_str(&call(5, "team_send", serde_json::json!({"team": "duo", "to": "alice", "text": "run the tests"})));
    input.push_str(&call(6, "agent_send", serde_json::json!({"name": "alice", "text": "status?"})));
    input.push_str(&call(7, "team_read", serde_json::json!({"team": "duo"})));
    input.push_str(&call(8, "team_post", serde_json::json!({"to": "*", "text": "x"})));
    input.push_str(&call(9, "agent_replies", serde_json::json!({})));
    input.push_str(&call(10, "agent_send", serde_json::json!({"name": "alice", "text": "and now?"})));
    let (_, out, err) = run(&d, &["mcp"], &input);
    let list: Vec<String> = out.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|v| v["id"] == 2)
        .map(|v| v["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str().map(String::from)).collect()).unwrap_or_default();
    for t in ["agent_send", "agent_replies", "agent_create", "team_send", "team_read"] {
        assert!(list.contains(&t.to_string()), "a session sees {}: {:?} {}", t, list.len(), err);
    }
    assert!(!list.contains(&"team_post".to_string()) && !list.contains(&"agent_note".to_string()), "a session has no agent tools");
    assert!(text_of(&out, 3).contains("expected one of none, ask"), "the schema refuses allow before the tool runs: {}", text_of(&out, 3));
    assert!(text_of(&out, 4).contains("Created $kit") && text_of(&out, 4).contains("mail_access ask"), "{}", text_of(&out, 4));
    assert!(text_of(&out, 5).contains("M:1 sent to team duo as session-"), "{}", text_of(&out, 5));
    assert!(text_of(&out, 6).contains("Queued for $alice"), "{}", text_of(&out, 6));
    assert_eq!(text_of(&out, 7), "none", "the session reads only lines for it: its own line is not one");
    assert!(text_of(&out, 8).contains("A session writes with team_send"), "{}", text_of(&out, 8));
    assert_eq!(text_of(&out, 9), "none");
    // the read tainted the session: another message to an agent now needs the person's yes
    assert!(text_of(&out, 10).contains("DRY RUN. E:TaintedSink delegate") && text_of(&out, 10).contains("team_read"), "{}", text_of(&out, 10));
    let reg: Value = serde_json::from_str(&std::fs::read_to_string(d.join(".penelope/agents.json")).unwrap()).unwrap();
    let kit = reg.as_array().unwrap().iter().find(|a| a["name"] == "kit").unwrap();
    assert!(kit["created_by"].as_str().unwrap().starts_with("session:"), "{}", kit);
    assert_eq!((kit["user_desktop"].as_bool(), kit["mail_access"].as_str()), (Some(false), Some("ask")));
    let inbox = std::fs::read_to_string(d.join(".penelope/agents/alice/inbox.jsonl")).unwrap();
    assert!(inbox.contains("status?") && !inbox.contains("and now?"), "{}", inbox);
}
