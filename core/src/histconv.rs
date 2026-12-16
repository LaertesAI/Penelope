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

/// A tool result that failed carries this prefix in the chat-completions format, which has no error flag.
const ERROR_PREFIX: &str = "[error] ";

/// An image part of the chat-completions format as an image block of the Messages format.
fn image_to_claude(part: &Value) -> Option<Value> {
    let url = part["image_url"]["url"].as_str().or(part["image_url"].as_str())?;
    if let Some(rest) = url.strip_prefix("data:") {
        let (head, data) = rest.split_once(',')?;
        let media = head.split(';').next().filter(|m| !m.is_empty()).unwrap_or("image/png");
        return Some(json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}}));
    }
    Some(json!({"type": "image", "source": {"type": "url", "url": url}}))
}

/// An image block of the Messages format as an image part of the chat-completions format.
fn image_to_openai(block: &Value) -> Option<Value> {
    let src = &block["source"];
    let url = match src["type"].as_str()? {
        "base64" => format!("data:{};base64,{}", src["media_type"].as_str().unwrap_or("image/png"), src["data"].as_str()?),
        "url" => src["url"].as_str()?.to_string(),
        _ => return None,
    };
    Some(json!({"type": "image_url", "image_url": {"url": url}}))
}

/// The content of a message of the person for the Messages format: text stays text, images become image blocks.
fn content_to_claude(content: &Value) -> Value {
    let Value::Array(parts) = content else { return json!(text_of(content)) };
    if !parts.iter().any(|p| p["type"] == "image_url" || p["type"] == "image") {
        return json!(text_of(content));
    }
    let blocks: Vec<Value> = parts.iter().filter_map(|p| match p["type"].as_str().unwrap_or("") {
        "text" => Some(json!({"type": "text", "text": p["text"]})),
        "image_url" => image_to_claude(p),
        "image" => Some(p.clone()),
        _ => None,
    }).collect();
    json!(blocks)
}

/// The content of a message of the person for the chat-completions format. Tool results are not part of it.
fn content_to_openai(content: &Value) -> Value {
    let Value::Array(parts) = content else { return json!(text_of(content)) };
    if !parts.iter().any(|p| p["type"] == "image" || p["type"] == "image_url") {
        return json!(text_of(content));
    }
    let blocks: Vec<Value> = parts.iter().filter_map(|p| match p["type"].as_str().unwrap_or("") {
        "text" => Some(json!({"type": "text", "text": p["text"]})),
        "image" => image_to_openai(p),
        "image_url" => Some(p.clone()),
        _ => None,
    }).collect();
    json!(blocks)
}

/// The text of a tool result. The chat-completions format holds no image in a tool message, so an image becomes a note.
fn result_text(content: &Value) -> String {
    match content {
        Value::Array(blocks) => blocks.iter().filter_map(|b| match b["type"].as_str().unwrap_or("") {
            "text" => b["text"].as_str().map(String::from),
            "image" | "image_url" => Some("[image not carried over]".to_string()),
            _ => None,
        }).collect::<Vec<_>>().join("\n"),
        other => text_of(other),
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
    // The Messages API refuses a history in which two tool_use blocks share an id. Older stored histories hold ids that
    // repeat (a provider that numbers its calls from 0 in every answer), so a repeated or missing id is replaced and the
    // results that follow are tied to the new one.
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut rename: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut unnamed: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    for m in history {
        match m["role"].as_str().unwrap_or("") {
            "assistant" => {
                let mut blocks = Vec::new();
                let said = text_of(&m["content"]);
                if !said.trim().is_empty() {
                    blocks.push(json!({"type": "text", "text": said}));
                }
                unnamed.clear();
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    let input = c["function"]["arguments"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}));
                    let raw = c["id"].as_str().unwrap_or("");
                    let id = if raw.is_empty() || used.contains(raw) { crate::llmstream::fresh_call_id() } else { raw.to_string() };
                    used.insert(id.clone());
                    if raw.is_empty() { unnamed.push_back(id.clone()); } else { rename.insert(raw.to_string(), id.clone()); }
                    blocks.push(json!({"type": "tool_use", "id": id, "name": c["function"]["name"], "input": input}));
                }
                if blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": "(no text)"}));
                }
                out.push(json!({"role": "assistant", "content": blocks}));
            }
            "tool" => {
                let raw = m["tool_call_id"].as_str().unwrap_or("");
                let id = if raw.is_empty() { unnamed.pop_front().unwrap_or_default() } else { rename.get(raw).cloned().unwrap_or_else(|| raw.to_string()) };
                let text = result_text(&m["content"]);
                let mut block = json!({"type": "tool_result", "tool_use_id": id, "content": text});
                if let Some(rest) = text.strip_prefix(ERROR_PREFIX) {
                    block["content"] = json!(rest);
                    block["is_error"] = json!(true);
                }
                // Results of one answer travel in one user message.
                match out.last_mut().filter(|l| l["role"] == "user" && l["content"].as_array().map(|a| a.iter().all(|b| b["type"] == "tool_result")).unwrap_or(false)) {
                    Some(last) => last["content"].as_array_mut().unwrap().push(block),
                    None => out.push(json!({"role": "user", "content": [block]})),
                }
            }
            "user" => out.push(json!({"role": "user", "content": content_to_claude(&m["content"])})),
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
                        let text = result_text(&b["content"]);
                        let text = if b["is_error"].as_bool().unwrap_or(false) && !text.starts_with(ERROR_PREFIX) { format!("{}{}", ERROR_PREFIX, text) } else { text };
                        out.push(json!({"role": "tool", "tool_call_id": b["tool_use_id"], "content": text}));
                    }
                    let rest: Vec<Value> = blocks.iter().filter(|b| b["type"] != "tool_result").cloned().collect();
                    let said = content_to_openai(&json!(rest));
                    if !said.as_str().map(|t| t.trim().is_empty()).unwrap_or(rest.is_empty()) {
                        out.push(json!({"role": "user", "content": said}));
                    }
                }
                other => out.push(json!({"role": "user", "content": content_to_openai(other)})),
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
/// The one line that stands for the tool calls of a turn: the names in the order of first use, at most 8, and the
/// number of calls when names repeat or were cut. Paths and commands stay out: the project graph holds that knowledge,
/// and the line costs about 15 tokens instead of one entry of up to 60 characters per call.
fn tools_line(tools: &[String]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for t in tools {
        if !names.contains(&t.as_str()) {
            names.push(t);
        }
    }
    let shown: Vec<&str> = names.iter().take(8).copied().collect();
    let mut line = format!("(tools used: {}", shown.join(", "));
    if names.len() > shown.len() {
        line.push_str(&format!(" +{}", names.len() - shown.len()));
    }
    if tools.len() > names.len() || names.len() > shown.len() {
        line.push_str(&format!("; {} calls", tools.len()));
    }
    line.push(')');
    line
}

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
                    push(&mut out, "assistant", &tools_line(&tools));
                    tools.clear();
                }
                push(&mut out, "user", i["t"].as_str().unwrap_or(""));
            }
            "reply" => {
                if !tools.is_empty() {
                    push(&mut out, "assistant", &tools_line(&tools));
                    tools.clear();
                }
                push(&mut out, "assistant", i["t"].as_str().unwrap_or(""));
            }
            "tool" => tools.push(i["name"].as_str().unwrap_or("?").to_string()),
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
        assert_eq!(m[1]["content"], "(tools used: read)\n\nI read it.\n\nThe bug is in line 40.");
        let many: Vec<String> = ["read", "read", "run", "a", "b", "c", "d", "e", "f", "g"].iter().map(|s| s.to_string()).collect();
        assert_eq!(tools_line(&many), "(tools used: read, run, a, b, c, d, e, f +1; 10 calls)");
        assert_eq!(tools_line(&["run".to_string(), "edit".to_string()]), "(tools used: run, edit)");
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

    #[test]
    fn images_and_error_flags_survive_the_move_between_the_formats() {
        let png = "data:image/png;base64,iVBORw0KGgo=";
        let o = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "what is in this"}, {"type": "image_url", "image_url": {"url": png}},
                                               {"type": "image_url", "image_url": {"url": "https://example.test/a.jpg"}}]}),
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "run", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "[error] NOT run. the command failed"}),
            json!({"role": "assistant", "content": "it failed"}),
        ];
        let a = convert(&o, "openai", "anthropic").unwrap();
        assert_eq!(a[0]["content"][1], json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}}));
        assert_eq!(a[0]["content"][2], json!({"type": "image", "source": {"type": "url", "url": "https://example.test/a.jpg"}}));
        assert_eq!(a[0]["content"][0]["text"], "what is in this");
        assert_eq!(a[2]["content"][0]["is_error"], json!(true));
        assert_eq!(a[2]["content"][0]["content"], "NOT run. the command failed");
        let back = convert(&a, "anthropic", "openai").unwrap();
        assert_eq!(back[0], o[0]);
        assert_eq!(back[2], o[2]);
        // an image in a tool result is named, not silently dropped
        let r = vec![json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": [{"type": "text", "text": "shot"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}}]}]})];
        assert_eq!(convert(&r, "anthropic", "openai").unwrap()[0]["content"], "shot\n[image not carried over]");
    }

    #[test]
    fn tool_use_ids_are_unique_after_the_move_and_each_result_follows_its_call() {
        // two answers of an old session, both numbered from call_0, and a call without any id
        let o = vec![
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "call_0", "type": "function", "function": {"name": "tree", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_0", "content": "first tree"}),
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "call_0", "type": "function", "function": {"name": "read", "arguments": "{}"}},
                                                                        {"type": "function", "function": {"name": "grep", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_0", "content": "the file"}),
            json!({"role": "tool", "content": "the matches"}),
            json!({"role": "assistant", "content": "done"}),
        ];
        let a = convert(&o, "openai", "anthropic").unwrap();
        let ids: Vec<String> = a.iter().flat_map(|m| m["content"].as_array().cloned().unwrap_or_default()).filter(|b| b["type"] == "tool_use").map(|b| b["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), 3, "{:?}", ids);
        let result_ids: Vec<String> = a.iter().flat_map(|m| m["content"].as_array().cloned().unwrap_or_default()).filter(|b| b["type"] == "tool_result").map(|b| b["tool_use_id"].as_str().unwrap().to_string()).collect();
        assert_eq!(result_ids, vec![ids[0].clone(), ids[1].clone(), ids[2].clone()]);
    }
}
