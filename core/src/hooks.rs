//! User hooks: shell commands from `config.json` that run around tool calls and prompts, as in Claude Code.
//! A command runs through the shell of the platform (`platform::shell`): `sh -c` on Unix, `cmd /S /C` on Windows. A hook
//! that must work on both writes a script file and calls it, or keeps to commands both shells know.
//!
//! ```json
//! "hooks": {
//!   "pre_tool":    [{"match": "write|edit", "command": "./scripts/guard.sh", "timeout": 30}],
//!   "post_tool":   [{"match": "write|edit", "command": "cargo fmt --check"}],
//!   "user_prompt": [{"command": "date +'Today is %F'"}]
//! }
//! ```
//!
//! A hook gets one JSON object on stdin (`event`, `tool`, `args`, and for `post_tool` also `ok` and `result`) and the
//! variables `PENELOPE_HOOK_EVENT` and `PENELOPE_TOOL`. It runs in the folder of the call.
//! - `pre_tool`: exit code 2 blocks the call, and its message (stderr, else stdout) is the reason the model reads. Any
//!   other code lets the call run.
//! - `post_tool`: what the hook prints is added to the tool result under "[hook]", so a formatter or a linter talks to
//!   the model. Exit code 2 marks the line as an error.
//! - `user_prompt`: what the hook prints reaches the model as a note with the request. Exit code 2 refuses the prompt.
//!
//! Five more events belong to the orchestration of clusters: `part_done`, `part_failed`, `validator_fail`,
//! `cluster_stuck` and `cluster_done`. The hook gets one JSON object on stdin (`event`, `cluster`, `profile`, `part`,
//! `state`, `error`, `result`), and `match` names the part (`*` for all). Exit code 2 blocks and returns the hook's
//! text to the orchestrator: a `part_done` hook refuses the part's result (the part fails with that text), a
//! `validator_fail` hook adds its text to the feedback of the next round, the other events put the text into the
//! cluster's memory and report stream and into the summary line. Any other exit code lets the cluster go on.
//!
//! `match` is a tool name, several names with `|`, or `*`. A hook over its `timeout` (default 30 s, at most 300 s) is
//! killed with its children. Output over 4000 characters is cut. Commands run through the shell with the rights of the
//! person, like the clipboard and `claude.command` settings: they come from `config.json`, never from the model.
//! `"hooks_enabled": false` switches all of them off.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::process::Stdio;
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT: u64 = 30;
const MAX_TIMEOUT: u64 = 300;
const OUTPUT_MAX: usize = 4000;

pub struct Outcome {
    pub code: i32,
    pub text: String,
    pub timed_out: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hook {
    pub matcher: String,
    pub command: String,
    pub timeout: u64,
}

/// The hooks of one event from the settings. A hook without a command is skipped.
pub fn hooks_for(ctx: &Ctx, event: &str) -> Vec<Hook> {
    if ctx.cfg["hooks_enabled"].as_bool() == Some(false) {
        return Vec::new();
    }
    ctx.cfg["hooks"][event].as_array().into_iter().flatten().filter_map(|h| {
        let command = h["command"].as_str().map(str::trim).filter(|c| !c.is_empty())?;
        Some(Hook {
            matcher: h["match"].as_str().unwrap_or("*").to_string(),
            command: command.to_string(),
            timeout: h["timeout"].as_u64().unwrap_or(DEFAULT_TIMEOUT).clamp(1, MAX_TIMEOUT),
        })
    }).collect()
}

fn matches(matcher: &str, tool: &str) -> bool {
    let m = matcher.trim();
    m.is_empty() || m == "*" || m.split('|').any(|p| p.trim() == tool)
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(OUTPUT_MAX) {
        Some((at, _)) => format!("{}\n[... cut]", &text[..at]),
        None => text.to_string(),
    }
}

/// Runs one hook command with `input` on stdin. Stdout and stderr come back in one text: stdout first.
pub fn run(hook: &Hook, event: &str, tool: &str, input: &Value, cwd: &str) -> Outcome {
    let mut cmd = crate::platform::shell(&hook.command);
    cmd.env("PENELOPE_HOOK_EVENT", event).env("PENELOPE_TOOL", tool)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if !cwd.is_empty() && std::path::Path::new(cwd).is_dir() {
        cmd.current_dir(cwd);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome { code: -1, text: format!("the hook could not start: {}", e), timed_out: false },
    };
    if let Some(mut stdin) = child.stdin.take() {
        let body = input.to_string();
        std::thread::spawn(move || { let _ = stdin.write_all(body.as_bytes()); });
    }
    let reader = |pipe: Option<Box<dyn Read + Send>>| std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.by_ref().take(1 << 20).read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).to_string()
    });
    let out = reader(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = reader(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let start = Instant::now();
    let (code, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.code().unwrap_or(-1), false),
            Ok(None) if start.elapsed() > Duration::from_secs(hook.timeout) => {
                crate::platform::kill_tree(child.id() as u64);
                let _ = child.kill();
                let _ = child.wait();
                break (-1, true);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break (-1, false),
        }
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    let mut text = out.trim_end().to_string();
    if !err.trim().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(err.trim_end());
    }
    if timed_out {
        text = format!("{}\n(the hook was killed after {} s)", text, hook.timeout).trim().to_string();
    }
    Outcome { code, text: cut(&text), timed_out }
}

fn cwd_of(args: &Value) -> String {
    args["cwd"].as_str().map(str::to_string).unwrap_or_else(|| std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default())
}

/// Runs the `pre_tool` hooks that match. The first hook that exits with 2 blocks the call: Some(text of the refusal).
pub fn pre_tool(ctx: &Ctx, tool: &str, args: &Value) -> Option<String> {
    let list = hooks_for(ctx, "pre_tool");
    if list.is_empty() {
        return None;
    }
    let cwd = cwd_of(args);
    let input = json!({"event": "pre_tool", "tool": tool, "args": args, "session": ctx.cfg["_session"]});
    for h in list.iter().filter(|h| matches(&h.matcher, tool)) {
        let o = run(h, "pre_tool", tool, &input, &cwd);
        if o.code == 2 || o.timed_out {
            let why = if o.text.is_empty() { "no reason given".to_string() } else { o.text };
            return Some(format!("NOT run. The hook `{}` blocked this call: {}", h.command, why));
        }
    }
    None
}

/// Runs the `post_tool` hooks that match. The text to add to the tool result, empty when no hook printed anything.
pub fn post_tool(ctx: &Ctx, tool: &str, args: &Value, result: &str, ok: bool) -> String {
    let list = hooks_for(ctx, "post_tool");
    if list.is_empty() {
        return String::new();
    }
    let cwd = cwd_of(args);
    let input = json!({"event": "post_tool", "tool": tool, "args": args, "ok": ok, "result": result.chars().take(4000).collect::<String>(), "session": ctx.cfg["_session"]});
    let mut added = Vec::new();
    for h in list.iter().filter(|h| matches(&h.matcher, tool)) {
        let o = run(h, "post_tool", tool, &input, &cwd);
        if !o.text.is_empty() {
            added.push(format!("[hook {}{}] {}", h.command, if o.code != 0 { format!(", exit {}", o.code) } else { String::new() }, o.text));
        }
    }
    added.join("\n")
}

/// Runs the `user_prompt` hooks. Ok(text for the model, maybe empty), or Err(reason) when a hook exits with 2.
pub fn user_prompt(ctx: &Ctx, prompt: &str) -> Result<String, String> {
    let list = hooks_for(ctx, "user_prompt");
    if list.is_empty() {
        return Ok(String::new());
    }
    let cwd = cwd_of(&Value::Null);
    let input = json!({"event": "user_prompt", "prompt": prompt, "session": ctx.cfg["_session"]});
    let mut added = Vec::new();
    for h in list.iter() {
        let o = run(h, "user_prompt", "", &input, &cwd);
        if o.code == 2 {
            return Err(format!("NOT sent. The hook `{}` refused this prompt: {}", h.command, if o.text.is_empty() { "no reason given" } else { &o.text }));
        }
        if o.code == 0 && !o.text.is_empty() {
            added.push(o.text);
        }
    }
    Ok(added.join("\n"))
}

/// The events of the orchestration of clusters.
pub const ORCH_EVENTS: [&str; 5] = ["part_done", "part_failed", "validator_fail", "cluster_stuck", "cluster_done"];

/// Runs the hooks of one orchestration event. `part` is the part the event is about, empty for a cluster event; a hook's
/// `match` is compared with it. The first hook that exits with 2 stops the rest and its text comes back; a hook over its
/// timeout is killed and does not block, a stuck hook must not stop a cluster.
pub fn orchestration(ctx: &Ctx, event: &str, part: &str, payload: &Value) -> Option<String> {
    if !ORCH_EVENTS.contains(&event) {
        return None;
    }
    let list = hooks_for(ctx, event);
    if list.is_empty() {
        return None;
    }
    let mut input = payload.clone();
    input["event"] = json!(event);
    input["part"] = json!(part);
    let cwd = cwd_of(payload);
    for h in list.iter().filter(|h| matches(&h.matcher, part)) {
        let o = run(h, event, part, &input, &cwd);
        if o.code == 2 && !o.timed_out {
            let why = if o.text.is_empty() { "no reason given".to_string() } else { o.text };
            return Some(format!("The hook `{}` blocked on {}: {}", h.command, event, why));
        }
    }
    None
}

/// The hooks as text for `/hooks` and `penelope hooks`.
pub fn report(ctx: &Ctx) -> String {
    let mut out = String::new();
    if ctx.cfg["hooks_enabled"].as_bool() == Some(false) {
        out.push_str("hooks are switched off (hooks_enabled is false)\n\n");
    }
    let mut n = 0;
    for event in ["pre_tool", "post_tool", "user_prompt", "part_done", "part_failed", "validator_fail", "cluster_stuck", "cluster_done"] {
        for h in hooks_for(ctx, event) {
            n += 1;
            out.push_str(&format!("{:<11} {:<14} {} (timeout {} s)\n", event, h.matcher, h.command, h.timeout));
        }
    }
    if n == 0 {
        out.push_str("no hooks. Add them to config.json, for example:\n\n  \"hooks\": {\"pre_tool\": [{\"match\": \"run\", \"command\": \"./guard.sh\"}],\n             \"post_tool\": [{\"match\": \"write|edit\", \"command\": \"cargo fmt --check\"}]}\n\npre_tool: exit 2 blocks the call and the message goes to the model.\npost_tool: the output is added to the tool result.\nuser_prompt: the output goes to the model with the request; exit 2 refuses it.\npart_done, part_failed, validator_fail, cluster_stuck, cluster_done: cluster events; exit 2 returns the text to the orchestrator.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_with(tag: &str, hooks: Value) -> (std::path::PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("penelope-hooks-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["hooks"] = hooks;
        ctx.cfg["edit_policy"] = json!("all");
        (dir, ctx)
    }

    /// A hook command in the syntax of the shell the runner uses: `sh -c` on Unix, `cmd /S /C` on Windows (see
    /// `platform::shell`). The two lines do the same: copy stdin, write to stderr, set an exit code, sleep.
    fn sh(unix: &str, windows: &str) -> String {
        if cfg!(windows) { windows.to_string() } else { unix.to_string() }
    }

    #[test]
    fn a_pre_hook_that_exits_with_2_blocks_the_call_and_the_model_reads_its_reason() {
        let (dir, ctx) = ctx_with("pre", json!({"pre_tool": [{"match": "write|edit", "command": sh("echo 'no edits on Fridays' >&2; exit 2", "(echo no edits on Fridays) 1>&2 & exit 2")}]}));
        let file = dir.join("a.txt");
        let call = json!({"path": "a.txt", "text": "hello\n", "cwd": dir.to_string_lossy()});
        let (said, ok) = crate::tools::dispatch_retry_plain(&ctx, "lead", "write", &call);
        assert!(!ok && said.contains("blocked this call: no edits on Fridays"), "{}", said);
        assert!(!file.exists(), "a blocked write must not happen");
        // a tool the matcher does not name runs untouched
        let (_, ok) = crate::tools::dispatch_retry_plain(&ctx, "lead", "tree", &json!({"cwd": dir.to_string_lossy()}));
        assert!(ok);
        // a hook that exits with 1 does not block
        let (_, mut ctx) = ctx_with("pre1", json!({"pre_tool": [{"command": "exit 1"}]}));
        ctx.cfg["edit_policy"] = json!("all");
        let (said, ok) = crate::tools::dispatch_retry_plain(&ctx, "lead", "write", &call);
        assert!(ok, "{}", said);
        assert!(file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_post_hook_adds_its_output_and_gets_the_call_and_the_result_as_json() {
        let copy = sh("cat > seen.json; echo \"checked $PENELOPE_TOOL\"", "findstr \"^\" > seen.json & echo checked %PENELOPE_TOOL%");
        let (dir, ctx) = ctx_with("post", json!({"post_tool": [{"match": "write", "command": copy}]}));
        let call = json!({"path": "a.txt", "text": "hello\n", "cwd": dir.to_string_lossy()});
        let (said, ok) = crate::tools::dispatch_retry_plain(&ctx, "lead", "write", &call);
        assert!(ok && said.contains(&format!("[hook {}", copy)) && said.contains("checked write"), "{}", said);
        let seen: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("seen.json")).unwrap()).unwrap();
        assert_eq!((seen["event"].as_str(), seen["tool"].as_str(), seen["ok"].as_bool(), seen["args"]["path"].as_str()), (Some("post_tool"), Some("write"), Some(true), Some("a.txt")));
        assert!(seen["result"].as_str().unwrap().len() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hook_over_its_timeout_is_killed_and_blocks_a_pre_call() {
        let (dir, ctx) = ctx_with("slow", json!({"pre_tool": [{"command": sh("sleep 20", "ping -n 21 127.0.0.1 > nul"), "timeout": 1}]}));
        let started = Instant::now();
        let said = pre_tool(&ctx, "write", &json!({"cwd": dir.to_string_lossy()})).unwrap();
        assert!(started.elapsed().as_secs() < 8, "the hook was not killed");
        assert!(said.contains("killed after 1 s"), "{}", said);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_prompt_hook_adds_context_or_refuses_and_the_switch_turns_all_hooks_off() {
        let (dir, mut ctx) = ctx_with("prompt", json!({"user_prompt": [{"command": "echo branch is main"}]}));
        assert_eq!(user_prompt(&ctx, "hi").unwrap(), "branch is main");
        ctx.cfg["hooks"] = json!({"user_prompt": [{"command": sh("cat > /dev/null; echo secrets in prompt >&2; exit 2", "findstr \"^\" > nul & (echo secrets in prompt) 1>&2 & exit 2")}]});
        assert!(user_prompt(&ctx, "key sk-123").unwrap_err().contains("refused this prompt: secrets in prompt"));
        ctx.cfg["hooks_enabled"] = json!(false);
        assert_eq!(user_prompt(&ctx, "key sk-123").unwrap(), "");
        assert!(report(&ctx).contains("switched off"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_matcher_takes_names_alternatives_and_a_star() {
        assert!(matches("*", "run") && matches("", "run") && matches("write|edit", "edit") && matches(" write | edit ", "edit"));
        assert!(!matches("write", "writer") && !matches("write|edit", "run"));
    }

    #[test]
    fn an_orchestration_hook_gets_the_event_as_json_and_exit_2_returns_its_text() {
        let copy = sh("cat > ev.json; echo 'no merge before review' >&2; exit 2", "findstr \"^\" > ev.json & (echo no merge before review) 1>&2 & exit 2");
        let (dir, ctx) = ctx_with("orch", json!({"part_done": [{"match": "coder", "command": copy}], "cluster_done": [{"command": "exit 1"}]}));
        let cwd = dir.to_string_lossy().to_string();
        let said = orchestration(&ctx, "part_done", "coder", &json!({"cluster": "c1", "profile": "solo", "result": "done", "cwd": cwd})).unwrap();
        assert!(said.contains("blocked on part_done: no merge before review"), "{}", said);
        let seen: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("ev.json")).unwrap()).unwrap();
        assert_eq!((seen["event"].as_str(), seen["part"].as_str(), seen["cluster"].as_str()), (Some("part_done"), Some("coder"), Some("c1")));
        // another part, another event, an exit code other than 2, and an unknown event do not block
        assert!(orchestration(&ctx, "part_done", "tester", &json!({"cwd": cwd})).is_none());
        assert!(orchestration(&ctx, "cluster_done", "", &json!({"cwd": cwd})).is_none());
        assert!(orchestration(&ctx, "pre_tool", "coder", &json!({})).is_none());
        let (_, mut off) = ctx_with("orchoff", json!({"cluster_done": [{"command": "echo x >&2; exit 2"}]}));
        assert!(orchestration(&off, "cluster_done", "", &json!({})).is_some() || cfg!(windows));
        off.cfg["hooks_enabled"] = json!(false);
        assert!(orchestration(&off, "cluster_done", "", &json!({})).is_none());
        assert!(report(&ctx).contains("part_done"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
