//! Moves a stored conversation between the two wire formats of the endpoints, so a chat can switch from a model of the
//! chat-completions kind (DeepSeek over OpenCode, a local server) to one of the Messages kind (Anthropic) and back
//! without starting a new session. Text, tool calls and tool results move over; thinking blocks stay behind, because a
//! signature is valid only for the model that wrote it.

use serde_json::{json, Value};

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// The history in the format `to` ("openai" or "anthropic"). The same format returns the messages unchanged.
pub fn convert(history: &[Value], from: &str, to: &str) -> Result<Vec<Value>, String> {
    match (from, to) {
        (a, b) if a == b => Ok(history.to_vec()),
        ("openai", "anthropic") => Ok(to_anthropic(history)),
        ("anthropic", "openai") => Ok(to_openai(history)),
        _ => Err(format!("no way to turn a {} history into {}", from, to)),
    }
}

fn to_anthropic(history: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in history {
        match m["role"].as_str().unwrap_or("") {
            "assistant" => {
                let mut blocks = Vec::new();
                let said = text_of(&m["content"]);
                if !said.trim().is_empty() {
                    blocks.push(json!({"type": "text", "text": said}));
                }
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    let input = c["function"]["arguments"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}));
                    blocks.push(json!({"type": "tool_use", "id": c["id"], "name": c["function"]["name"], "input": input}));
                }
                if blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": "(no text)"}));
                }
                out.push(json!({"role": "assistant", "content": blocks}));
            }
            "tool" => {
                let block = json!({"type": "tool_result", "tool_use_id": m["tool_call_id"], "content": text_of(&m["content"])});
                // Results of one answer travel in one user message.
                match out.last_mut().filter(|l| l["role"] == "user" && l["content"].as_array().map(|a| a.iter().all(|b| b["type"] == "tool_result")).unwrap_or(false)) {
                    Some(last) => last["content"].as_array_mut().unwrap().push(block),
                    None => out.push(json!({"role": "user", "content": [block]})),
                }
            }
            "user" => out.push(json!({"role": "user", "content": text_of(&m["content"])})),
            _ => {}
        }
    }
    out
}

fn to_openai(history: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in history {
        match m["role"].as_str().unwrap_or("") {
            "assistant" => {
                let said = text_of(&m["content"]);
                let calls: Vec<Value> = m["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use")
                    .map(|b| json!({"id": b["id"], "type": "function", "function": {"name": b["name"], "arguments": b["input"].to_string()}})).collect();
                let mut msg = json!({"role": "assistant", "content": if said.trim().is_empty() && !calls.is_empty() { Value::Null } else { json!(said) }});
                if !calls.is_empty() {
                    msg["tool_calls"] = json!(calls);
                }
                out.push(msg);
            }
            "user" => match &m["content"] {
                Value::Array(blocks) => {
                    for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                        out.push(json!({"role": "tool", "tool_call_id": b["tool_use_id"], "content": text_of(&b["content"])}));
                    }
                    let said = text_of(&m["content"]);
                    if !said.trim().is_empty() {
                        out.push(json!({"role": "user", "content": said}));
                    }
                }
                other => out.push(json!({"role": "user", "content": text_of(other)})),
            },
            _ => {}
        }
    }
    out
}

/// Characters of an earlier conversation that go along when the chat moves to the claude command.
const CARRY_MAX: usize = 8_000;

/// The earlier conversation as plain text for a model of another kind: what the person and the agent said and one line
/// per tool call, without tool results. The newest part stays when the text is too long.
pub fn carry_text(history: &[Value]) -> String {
    let all = crate::compact::transcript(history);
    let n = all.chars().count();
    if n <= CARRY_MAX {
        return all;
    }
    let tail: String = all.chars().skip(n - CARRY_MAX).collect();
    format!("[... the start of the conversation is left out ...]\n{}", tail)
}

/// Chat-completions messages from the transcript of a session that ran through the claude command, which keeps no
/// message history of its own that Penelope can read. The person's requests and the agent's answers alternate; tool
/// cards become one line in the answer. An unanswered last request is dropped: the next turn adds its own.
pub fn from_transcript(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut tools: Vec<String> = Vec::new();
    let push = |out: &mut Vec<Value>, role: &str, text: &str| {
        if text.trim().is_empty() {
            return;
        }
        match out.last_mut().filter(|l| l["role"] == role) {
            Some(last) => last["content"] = json!(format!("{}\n\n{}", last["content"].as_str().unwrap_or(""), text)),
            None => out.push(json!({"role": role, "content": text})),
        }
    };
    for i in items {
        match i["k"].as_str().unwrap_or("") {
            "user" => {
                if !tools.is_empty() {
                    push(&mut out, "assistant", &format!("(tools used: {})", tools.join(", ")));
                    tools.clear();
                }
                push(&mut out, "user", i["t"].as_str().unwrap_or(""));
            }
            "reply" => {
                if !tools.is_empty() {
                    push(&mut out, "assistant", &format!("(tools used: {})", tools.join(", ")));
                    tools.clear();
                }
                push(&mut out, "assistant", i["t"].as_str().unwrap_or(""));
            }
            "tool" => tools.push(format!("{}({})", i["name"].as_str().unwrap_or("?"), i["detail"].as_str().unwrap_or("").chars().take(60).collect::<String>())),
            _ => {}
        }
    }
    if out.last().map(|l| l["role"] == "user").unwrap_or(false) {
        out.pop();
    }
    if out.first().map(|f| f["role"] == "assistant").unwrap_or(false) {
        out.remove(0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openai() -> Vec<Value> {
        vec![
            json!({"role": "user", "content": "read a.rs and b.rs"}),
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"path\": \"a.rs\"}"}},
                {"id": "c2", "type": "function", "function": {"name": "read", "arguments": "{\"path\": \"b.rs\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "fn a() {}"}),
            json!({"role": "tool", "tool_call_id": "c2", "content": "fn b() {}"}),
            json!({"role": "assistant", "content": "both read"}),
        ]
    }

    #[test]
    fn a_tool_chat_goes_to_the_messages_format_with_one_result_message_per_answer() {
        let a = convert(&openai(), "openai", "anthropic").unwrap();
        assert_eq!(a.len(), 4);
        assert_eq!(a[1]["content"][0]["type"], "tool_use");
        assert_eq!(a[1]["content"][1]["input"]["path"], "b.rs");
        assert_eq!(a[2]["role"], "user");
        assert_eq!(a[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(a[2]["content"][1]["tool_use_id"], "c2");
        assert_eq!(a[3]["content"][0]["text"], "both read");
    }

    #[test]
    fn the_round_trip_keeps_calls_results_and_text() {
        let back = convert(&convert(&openai(), "openai", "anthropic").unwrap(), "anthropic", "openai").unwrap();
        assert_eq!(back.len(), 5);
        assert_eq!(back[1]["tool_calls"][1]["function"]["name"], "read");
        assert_eq!(back[1]["tool_calls"][1]["function"]["arguments"], "{\"path\":\"b.rs\"}");
        assert!(back[1]["content"].is_null());
        assert_eq!(back[2], json!({"role": "tool", "tool_call_id": "c1", "content": "fn a() {}"}));
        assert_eq!(back[4]["content"], "both read");
    }

    #[test]
    fn a_claude_transcript_becomes_alternating_messages_and_an_endpoint_history_becomes_a_carry_text() {
        let items = vec![
            json!({"k": "user", "t": "fix the parser"}),
            json!({"k": "tool", "name": "read", "detail": "src/parser.rs", "ok": true}),
            json!({"k": "reply", "t": "I read it."}),
            json!({"k": "reply", "t": "The bug is in line 40."}),
            json!({"k": "note", "label": "mode", "t": "mode code"}),
            json!({"k": "user", "t": "and the tests?"}),
        ];
        let m = from_transcript(&items);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0]["content"], "fix the parser");
        assert_eq!(m[1]["content"], "(tools used: read(src/parser.rs))\n\nI read it.\n\nThe bug is in line 40.");
        let text = carry_text(&openai());
        assert!(text.contains("PERSON: read a.rs and b.rs") && text.contains("AGENT CALLED: read(a.rs)") && !text.contains("fn a()"), "{}", text);
    }

    #[test]
    fn thinking_blocks_and_array_results_are_dropped_or_flattened() {
        let a = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
            json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "hmm", "signature": "s"}, {"type": "text", "text": "ok"},
                {"type": "tool_use", "id": "t1", "name": "grep", "input": {"pattern": "x"}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "line 1"}], "is_error": false}]}),
        ];
        let o = convert(&a, "anthropic", "openai").unwrap();
        assert_eq!(o.len(), 3);
        assert_eq!(o[0]["content"], "hi");
        assert_eq!(o[1]["content"], "ok");
        assert!(!o[1].to_string().contains("hmm"));
        assert_eq!(o[2]["content"], "line 1");
        assert!(convert(&a, "anthropic", "claude-cli").is_err());
    }
}
