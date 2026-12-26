//! The weaker model. It reads long tool output so that the main model gets a few lines.

use crate::llm::Usage;
use serde_json::Value;
use std::io::{Read, Write};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// One question to a model described by `{"kind": ..., "model": ...}`. Returns the answer text.
pub fn ask(model: &Value, system: &str, user: &str) -> Result<String, String> {
    ask_count(model, system, user).map(|(text, _, _)| text)
}

/// The same question, with the tokens in and out. Book a call with `ask_usage`: it knows what came from the cache.
pub fn ask_count(model: &Value, system: &str, user: &str) -> Result<(String, u64, u64), String> {
    ask_usage(model, system, user).map(|(text, used)| (text, used.tokens_in, used.tokens_out))
}

/// The same question, with what the endpoint counted, for `cost::record_usage`. The claude command in text form reports
/// no usage, so its numbers stay zero rather than a guess.
pub fn ask_usage(model: &Value, system: &str, user: &str) -> Result<(String, Usage), String> {
    if let Some(family) = crate::crew::family_of(model) {
        return Err(format!("{} 1 is one of the Laertes families and is in training. Choose a hosted model for this role.", family));
    }
    match model["kind"].as_str().unwrap_or("claude-cli") {
        kind if crate::llm::is_api(kind) => ask_api(model, system, user),
        _ => ask_claude_cli(model, system, user).map(|t| (t, Usage::default())),
    }
}

/// Like `ask_usage`, bounded by an overall wall-clock timeout of `timeout_secs` seconds and an optional cancel flag.
/// Caps `model["timeout"]` to `timeout_secs` and enforces the wall-clock deadline across retries and subprocesses
/// while keeping execution on the calling thread so thread-local policy/cloud state stays intact.
pub fn ask_usage_with_timeout(
    model: &Value,
    system: &str,
    user: &str,
    timeout_secs: u64,
    cancel: Option<&AtomicBool>,
) -> Result<(String, Usage), String> {
    if let Some(family) = crate::crew::family_of(model) {
        return Err(format!("{} 1 is one of the Laertes families and is in training. Choose a hosted model for this role.", family));
    }
    let ambient = crate::modes::current_cancel();
    let is_cancelled = || {
        cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false)
            || ambient.as_ref().map(|c| c.load(Ordering::SeqCst)).unwrap_or(false)
    };
    if is_cancelled() {
        return Err("stopped".to_string());
    }
    let timeout_secs = timeout_secs.max(1);
    let mut bounded = model.clone();
    if let Some(obj) = bounded.as_object_mut() {
        let eff = obj.get("timeout").and_then(|v| v.as_u64()).map(|t| t.min(timeout_secs)).unwrap_or(timeout_secs);
        obj.insert("timeout".to_string(), serde_json::json!(eff));
    }
    let inner_cancel = AtomicBool::new(false);
    let timed_out = AtomicBool::new(false);
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let inner_ref = &inner_cancel;
    let timed_out_ref = &timed_out;
    let is_cancelled_ref = &is_cancelled;
    let res = std::thread::scope(|s| {
        s.spawn(move || {
            loop {
                if is_cancelled_ref() {
                    inner_ref.store(true, Ordering::SeqCst);
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    timed_out_ref.store(true, Ordering::SeqCst);
                    inner_ref.store(true, Ordering::SeqCst);
                    break;
                }
                let step = (deadline - now).min(Duration::from_millis(50));
                match done_rx.recv_timeout(step) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                }
            }
        });
        let r = match bounded["kind"].as_str().unwrap_or("claude-cli") {
            kind if crate::llm::is_api(kind) => ask_api_with_cancel(&bounded, system, user, Some(&inner_cancel)),
            _ => ask_claude_cli_with_cancel(&bounded, system, user, Some(&inner_cancel)).map(|t| (t, Usage::default())),
        };
        drop(done_tx);
        r
    });
    match res {
        Ok(ok) => Ok(ok),
        Err(e) => {
            if timed_out.load(Ordering::SeqCst) && !is_cancelled() {
                Err(format!("weak model timed out after {}s", timeout_secs))
            } else {
                Err(e)
            }
        }
    }
}

/// The same question, with the tokens the endpoint counted booked in `usage.json` under `role`. A model that reports no
/// usage (the claude command in text form) books nothing.
pub fn ask_booked(ctx: &crate::config::Ctx, role: &str, model: &Value, system: &str, user: &str) -> Result<String, String> {
    let (text, used) = ask_usage(model, system, user)?;
    crate::cost::record_usage(ctx, role, &used.model_name(model["model"].as_str().unwrap_or("")), &used);
    Ok(text)
}

fn ask_claude_cli(model: &Value, system: &str, user: &str) -> Result<String, String> {
    ask_claude_cli_with_cancel(model, system, user, None)
}

fn ask_claude_cli_with_cancel(model: &Value, system: &str, user: &str, cancel: Option<&AtomicBool>) -> Result<String, String> {
    if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
        return Err("stopped".to_string());
    }
    let mut cmd = crate::claudecli::print_command(&Value::Null);
    cmd.env("DISABLE_PROMPT_CACHING", "1");          // one question, one answer: nobody reads a cache of it
    // The system text goes in as the system prompt, not as the first user words: the default prompt of the claude command
    // talks about tools and MCP servers, and a model that has none of them then reports Penelope's tools as
    // disconnected. The notice tells it that this call has no tools and needs none.
    let system = format!("{}\n\nThis call has no tools and no MCP servers, and none are needed. Answer from the text you are given. Do not report on tools or connections.", system);
    cmd.args(["-p", "--system-prompt", &system, "--model", model["model"].as_str().unwrap_or("haiku"), "--output-format", "text", "--tools", "",
              "--strict-mcp-config", "--mcp-config", "{\"mcpServers\":{}}"]);
    if let Some(level) = crate::llm::effort(model) {
        cmd.args(["--effort", level]);
    }
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().map_err(|e| format!("cannot start the claude command: {}", e))?;
    child.stdin.take().unwrap().write_all(user.as_bytes()).map_err(|e| e.to_string())?;
    if cancel.is_none() {
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!("the claude command ended with {}", out.status));
        }
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let status = loop {
        if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err("stopped".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(e.to_string());
            }
        }
    };
    let buf = reader.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("the claude command ended with {}", status));
    }
    Ok(String::from_utf8_lossy(&buf).trim().to_string())
}

/// One question through an HTTP endpoint, in the format of the setting's kind and without tools.
fn ask_api(model: &Value, system: &str, user: &str) -> Result<(String, Usage), String> {
    let cancel = crate::modes::current_cancel();
    ask_api_with_cancel(model, system, user, cancel.as_deref())
}

fn ask_api_with_cancel(model: &Value, system: &str, user: &str, cancel: Option<&AtomicBool>) -> Result<(String, Usage), String> {
    let reply = crate::llm::chat_cancel(model, system, &[crate::llm::user_message(user)], &[], cancel)?;
    if reply.text.is_empty() {
        return Err(format!("no answer text in the response (stop reason {})", reply.stop));
    }
    let mut used = Usage { cache_read_half: crate::llm::model_uses_half_cache_rate(model), steps: 1, ..Usage::default() };
    used.add(&reply);
    Ok((reply.text, used))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicBool, Arc};

    #[test]
    fn preset_cancel_aborts_weak_ask_at_once() {
        let cancel = Arc::new(AtomicBool::new(true));
        let model = serde_json::json!({"kind": "openai", "base_url": "http://127.0.0.1:9/v1", "model": "m"});
        let err = crate::modes::with_cancel(&cancel, || ask(&model, "sys", "usr")).unwrap_err();
        assert_eq!(err, "stopped");
    }

    #[test]
    fn ask_usage_with_timeout_aborts_when_cancel_is_set() {
        let cancel = AtomicBool::new(true);
        let model = serde_json::json!({"kind": "openai", "base_url": "http://127.0.0.1:9/v1", "model": "m"});
        let err = ask_usage_with_timeout(&model, "sys", "usr", 45, Some(&cancel)).unwrap_err();
        assert_eq!(err, "stopped");
    }
}
