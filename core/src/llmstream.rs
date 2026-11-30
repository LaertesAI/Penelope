//! Streamed answers of the two wire formats (`stream: true`, server-sent events). A worker thread reads the events and
//! builds the same JSON a plain answer has, so `llm::chat_stream` parses one shape. The caller's thread gets the pieces
//! of text and thinking while they arrive and watches the cancel flag every 50 ms, so a stop ends the wait at once.
//!
//! Failure rules: a refused request (status 400, 405, 415, 422, 501) is reported as `Outcome::Refused` and the caller
//! sends the plain request. 429 and 5xx before the first event are tried again twice, as in the plain path. An error
//! event, a cut connection or silence after the first event ends the call with an error, because the pieces are on
//! the screen already and a second request would write them twice.

use serde_json::{json, Value};
use std::io::BufRead;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// One piece of an answer while it is written.
pub enum Piece<'a> {
    Text(&'a str),
    Thinking(&'a str),
}

pub enum Outcome {
    /// The answer in the shape of a plain answer of the format.
    Answer(Value),
    /// The endpoint does not take a streamed request.
    Refused,
}

enum Msg {
    Piece(bool, String),
    End(Result<Outcome, String>),
}

/// The whole stream may last this many times the idle limit of the setting `timeout`.
const DEADLINE_FACTOR: u64 = 6;

#[allow(clippy::too_many_arguments)]
pub fn run(url: &str, headers: &[(String, String)], body: &Value, key: &str, seconds: u64, cancel: Option<&AtomicBool>, anthropic: bool,
           on_piece: &mut dyn FnMut(Piece)) -> Result<Outcome, String> {
    if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
        return Err("stopped".to_string());
    }
    let (tx, rx) = mpsc::channel();
    let abort = Arc::new(AtomicBool::new(false));
    let (url_w, headers_w, body_w, key_w, abort_w) = (url.to_string(), headers.to_vec(), body.clone(), key.to_string(), abort.clone());
    std::thread::spawn(move || {
        let end = worker(&url_w, &headers_w, &body_w, &key_w, seconds, &abort_w, anthropic, &tx);
        let _ = tx.send(Msg::End(end));
    });
    loop {
        if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
            abort.store(true, Ordering::SeqCst);
            return Err("stopped".to_string());
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Msg::Piece(false, s)) => on_piece(Piece::Text(&s)),
            Ok(Msg::Piece(true, s)) => on_piece(Piece::Thinking(&s)),
            Ok(Msg::End(result)) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(format!("no answer from {}", url)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn worker(url: &str, headers: &[(String, String)], body: &Value, key: &str, seconds: u64, abort: &AtomicBool, anthropic: bool,
          tx: &mpsc::Sender<Msg>) -> Result<Outcome, String> {
    let mut wait = 2;
    for attempt in 0..3 {
        if abort.load(Ordering::SeqCst) {
            return Err("stopped".to_string());
        }
        let mut req = crate::net::agent_stream(seconds).post(url).set("accept", "text/event-stream");
        for (name, value) in headers {
            req = req.set(name, value);
        }
        let resp = match req.send_json(body.clone()) {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => return Err(format!("no answer from {}: {}", url, crate::llm::scrub(&e.to_string(), key))),
        };
        let status = resp.status();
        if (300..400).contains(&status) {
            let to = resp.header("location").unwrap_or("an address the answer did not name").to_string();
            return Err(format!("{} answered with a redirect to {}. Redirects are not followed, so the key cannot travel to another host.", url, to));
        }
        if (200..300).contains(&status) {
            let event_stream = resp.content_type().contains("event-stream");
            let mut reader: Box<dyn BufRead> = if event_stream {
                Box::new(std::io::BufReader::new(resp.into_reader()))
            } else {
                // A server that ignores `stream` sends one JSON body. A server that streams without the header sends
                // events; the text tells them apart.
                let text = resp.into_string().map_err(|e| format!("the answer of {} could not be read: {}", url, e))?;
                let text = crate::llm::scrub(&text, key);
                if !text.trim_start().starts_with("data:") && !text.trim_start().starts_with("event:") {
                    return serde_json::from_str(&text).map(Outcome::Answer).map_err(|_| format!("{} answered with text that is no JSON", url));
                }
                Box::new(std::io::Cursor::new(text.into_bytes()))
            };
            return read_events(&mut *reader, url, key, seconds, abort, anthropic, tx).map(Outcome::Answer);
        }
        let retry_after = resp.header("retry-after").and_then(|s| s.parse::<u64>().ok());
        let text = crate::llm::scrub(&resp.into_string().unwrap_or_default(), key);
        if (status == 429 || status >= 500) && attempt < 2 {
            if !crate::llm::sleep_cancel(retry_after.unwrap_or(wait).min(20), Some(abort)) {
                return Err("stopped".to_string());
            }
            wait *= 3;
            continue;
        }
        if matches!(status, 400 | 405 | 415 | 422 | 501) {
            return Ok(Outcome::Refused);
        }
        return Err(crate::llm::status_error(url, status, &text));
    }
    Err(format!("{} gave no answer in 3 tries", url))
}

/// Reads events until the stream ends and returns the assembled answer.
fn read_events(reader: &mut dyn BufRead, url: &str, key: &str, seconds: u64, abort: &AtomicBool, anthropic: bool, tx: &mpsc::Sender<Msg>) -> Result<Value, String> {
    let started = Instant::now();
    let mut emit = |thinking: bool, s: &str| -> Result<(), String> {
        if s.is_empty() {
            return Ok(());
        }
        tx.send(Msg::Piece(thinking, s.to_string())).map_err(|_| "stopped".to_string())
    };
    let mut open = OpenAi::default();
    let mut claude = Claude::default();
    let mut data = String::new();
    let mut line = String::new();
    let mut ended = false;
    loop {
        if abort.load(Ordering::SeqCst) {
            return Err("stopped".to_string());
        }
        if started.elapsed() > Duration::from_secs(seconds.max(1) * DEADLINE_FACTOR) {
            return Err(format!("the stream of {} ran longer than {} seconds and was cut", url, seconds.max(1) * DEADLINE_FACTOR));
        }
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) =>
                return Err(format!("the stream of {} went silent for {} seconds", url, seconds)),
            Err(e) => return Err(format!("the stream of {} broke off: {}", url, crate::llm::scrub(&e.to_string(), key))),
        };
        let eof = n == 0;
        let text = line.trim_end_matches(['\r', '\n']);
        if !eof && !text.is_empty() {
            if let Some(rest) = text.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            }
            continue;          // `event:`, `id:`, `retry:` and comment lines carry nothing the JSON does not say
        }
        // A blank line or the end of the stream: the event is complete.
        if !data.is_empty() {
            let payload = std::mem::take(&mut data);
            let payload = payload.trim();
            if payload == "[DONE]" {
                ended = true;
            } else if let Ok(v) = serde_json::from_str::<Value>(payload) {
                if anthropic { claude.feed(&v, &mut emit)? } else { open.feed(&v, &mut emit)? }
            }
            // Text that is no JSON (a proxy's note) is skipped.
        }
        if ended || eof || (anthropic && claude.stopped) {
            break;
        }
    }
    if anthropic { claude.finish() } else { open.finish() }
}

/// An error object in a stream event.
fn error_in(v: &Value) -> Option<String> {
    let e = &v["error"];
    if e.is_null() {
        return None;
    }
    let said = e["message"].as_str().or(e.as_str()).map(String::from).unwrap_or_else(|| e.to_string());
    let kind = e["type"].as_str().map(|t| format!(" ({})", t)).unwrap_or_default();
    Some(format!("the provider reported an error inside the stream: {}{}", said.chars().take(300).collect::<String>(), kind))
}

/// Chat completions: `choices[0].delta` with `content`, `reasoning_content` and `tool_calls` by index.
#[derive(Default)]
struct OpenAi {
    text: String,
    thinking: String,
    /// id, name and the arguments text of every call, in the order of their index.
    calls: Vec<(String, String, String)>,
    indexes: Vec<i64>,
    finish: String,
    usage: Value,
    any: bool,
}

impl OpenAi {
    fn feed(&mut self, v: &Value, emit: &mut dyn FnMut(bool, &str) -> Result<(), String>) -> Result<(), String> {
        if let Some(e) = error_in(v) {
            return Err(e);
        }
        self.any = true;
        if v["usage"].is_object() {
            self.usage = v["usage"].clone();
        }
        let choice = &v["choices"][0];
        if let Some(f) = choice["finish_reason"].as_str().filter(|f| !f.is_empty()) {
            self.finish = f.to_string();
        }
        let delta = &choice["delta"];
        for field in ["reasoning_content", "reasoning"] {
            if let Some(t) = delta[field].as_str().filter(|t| !t.is_empty()) {
                self.thinking.push_str(t);
                emit(true, t)?;
                break;
            }
        }
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            self.text.push_str(t);
            emit(false, t)?;
        }
        for c in delta["tool_calls"].as_array().into_iter().flatten() {
            let id = c["id"].as_str().unwrap_or("");
            // A chunk names its call by index. A provider without an index starts a call with a new id and goes on with the last.
            let index = c["index"].as_i64().unwrap_or_else(|| {
                if !id.is_empty() && self.calls.last().map(|l| l.0 != id).unwrap_or(true) { self.indexes.len() as i64 } else { self.indexes.last().copied().unwrap_or(0) }
            });
            let at = match self.indexes.iter().position(|i| *i == index) {
                Some(at) => at,
                None => {
                    self.indexes.push(index);
                    self.calls.push((String::new(), String::new(), String::new()));
                    self.calls.len() - 1
                }
            };
            let call = &mut self.calls[at];
            if !id.is_empty() && call.0.is_empty() {
                call.0 = id.to_string();
            }
            if let Some(name) = c["function"]["name"].as_str().filter(|n| !n.is_empty()) {
                if call.1.is_empty() {
                    call.1 = name.to_string();
                } else if call.1 != name && !call.1.ends_with(name) {
                    call.1.push_str(name);          // the name arrives in pieces
                }
            }
            if let Some(a) = c["function"]["arguments"].as_str() {
                call.2.push_str(a);
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Value, String> {
        if !self.any {
            return Err("the stream ended without an answer".to_string());
        }
        if self.finish.is_empty() {
            return Err("the stream ended before the answer was complete (no finish reason). Nothing was kept of it.".to_string());
        }
        let mut message = json!({"role": "assistant", "content": if self.text.is_empty() { Value::Null } else { json!(self.text) }});
        if !self.thinking.is_empty() {
            message["reasoning_content"] = json!(self.thinking);          // DeepSeek wants it back in the next request
        }
        if !self.calls.is_empty() {
            message["tool_calls"] = self.calls.iter().enumerate().map(|(i, (id, name, args))| json!({
                "id": if id.is_empty() { format!("call_{}", i) } else { id.clone() }, "type": "function", "function": {"name": name, "arguments": args}})).collect();
        }
        let mut out = json!({"choices": [{"message": message, "finish_reason": self.finish}]});
        if self.usage.is_object() {
            out["usage"] = self.usage;
        }
        Ok(out)
    }
}

/// The Messages API: content blocks that start, grow by deltas and stop.
#[derive(Default)]
struct Claude {
    blocks: Vec<(i64, Value, String)>,
    usage: serde_json::Map<String, Value>,
    stop: String,
    details: Value,
    started: bool,
    stopped: bool,
}

impl Claude {
    fn feed(&mut self, v: &Value, emit: &mut dyn FnMut(bool, &str) -> Result<(), String>) -> Result<(), String> {
        match v["type"].as_str().unwrap_or("") {
            "error" => return Err(error_in(v).unwrap_or_else(|| "the provider reported an error inside the stream".to_string())),
            "message_start" => {
                self.started = true;
                if let Some(u) = v["message"]["usage"].as_object() {
                    self.usage.extend(u.clone());
                }
            }
            "content_block_start" => {
                let index = v["index"].as_i64().unwrap_or(self.blocks.len() as i64);
                let mut block = v["content_block"].clone();
                if block["type"] == "text" && !block["text"].is_string() {
                    block["text"] = json!("");
                }
                if block["type"] == "text" {
                    if let Some(t) = block["text"].as_str().filter(|t| !t.is_empty()) {
                        emit(false, t)?;
                    }
                }
                self.blocks.push((index, block, String::new()));
            }
            "content_block_delta" => {
                let index = v["index"].as_i64().unwrap_or(-1);
                let d = &v["delta"];
                let Some(at) = self.blocks.iter().position(|b| b.0 == index) else { return Ok(()) };
                let (_, block, partial) = &mut self.blocks[at];
                match d["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        let t = d["text"].as_str().unwrap_or("");
                        let whole = format!("{}{}", block["text"].as_str().unwrap_or(""), t);
                        block["text"] = json!(whole);
                        emit(false, t)?;
                    }
                    "thinking_delta" => {
                        let t = d["thinking"].as_str().unwrap_or("");
                        let whole = format!("{}{}", block["thinking"].as_str().unwrap_or(""), t);
                        block["thinking"] = json!(whole);
                        emit(true, t)?;
                    }
                    "signature_delta" => {
                        let whole = format!("{}{}", block["signature"].as_str().unwrap_or(""), d["signature"].as_str().unwrap_or(""));
                        block["signature"] = json!(whole);
                    }
                    "input_json_delta" => partial.push_str(d["partial_json"].as_str().unwrap_or("")),
                    _ => {}
                }
            }
            "content_block_stop" => {}
            "message_delta" => {
                if let Some(s) = v["delta"]["stop_reason"].as_str() {
                    self.stop = s.to_string();
                }
                if !v["delta"]["stop_details"].is_null() {
                    self.details = v["delta"]["stop_details"].clone();
                }
                if let Some(u) = v["usage"].as_object() {
                    for (k, val) in u.iter().filter(|(_, val)| !val.is_null()) {
                        self.usage.insert(k.clone(), val.clone());
                    }
                }
            }
            "message_stop" => self.stopped = true,
            _ => {}          // ping and event types of a later version
        }
        Ok(())
    }

    fn finish(self) -> Result<Value, String> {
        if !self.started && self.blocks.is_empty() {
            return Err("the stream ended without an answer".to_string());
        }
        if !self.stopped && self.stop.is_empty() {
            return Err("the stream ended before the answer was complete (no message_stop). Nothing was kept of it.".to_string());
        }
        let blocks: Vec<Value> = self.blocks.into_iter().map(|(_, mut block, partial)| {
            if block["type"] == "tool_use" {
                block["input"] = if partial.trim().is_empty() { json!({}) } else { serde_json::from_str(&partial).unwrap_or_else(|_| json!({})) };
            }
            block
        }).collect();
        let mut out = json!({"content": blocks, "usage": Value::Object(self.usage)});
        out["stop_reason"] = json!(self.stop);
        if !self.details.is_null() {
            out["stop_details"] = self.details;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{chat_stream, fake, run_loop_stream, Usage};
    use std::sync::atomic::AtomicBool;

    fn ev(v: Value) -> String {
        format!("data: {}\n\n", v)
    }

    fn delta(content: &str) -> Value {
        json!({"choices": [{"index": 0, "delta": {"content": content}, "finish_reason": null}]})
    }

    fn openai(address: &str, name: &str) -> Value {
        std::env::set_var("PENELOPE_TEST_KEY_STREAM", "test-key-stream-0123456789");
        json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": name, "api_key_env": "PENELOPE_TEST_KEY_STREAM"})
    }

    fn claude(address: &str, name: &str) -> Value {
        std::env::set_var("PENELOPE_TEST_KEY_STREAM", "test-key-stream-0123456789");
        json!({"kind": "anthropic", "base_url": address, "model": name, "api_key_env": "PENELOPE_TEST_KEY_STREAM"})
    }

    fn hello() -> Vec<Value> {
        vec![json!({"role": "user", "content": "hello"})]
    }

    fn collect(model: &Value, tools: &[Value]) -> (Result<crate::llm::Reply, String>, Vec<(bool, String, u128)>) {
        let started = Instant::now();
        let mut pieces = Vec::new();
        let reply = chat_stream(model, "", &hello(), tools, None, Some(&mut |p: Piece| match p {
            Piece::Text(t) => pieces.push((false, t.to_string(), started.elapsed().as_millis())),
            Piece::Thinking(t) => pieces.push((true, t.to_string(), started.elapsed().as_millis())),
        }));
        (reply, pieces)
    }

    #[test]
    fn text_pieces_arrive_while_the_server_still_writes_and_the_usage_comes_last() {
        let (address, seen) = fake::serve_stream(vec![(200, "text/event-stream", vec![
            (0, ev(json!({"choices": [{"delta": {"role": "assistant", "content": ""}}]}))),
            (0, ev(delta("Hel"))),
            (250, ev(delta("lo"))),
            (250, ev(delta(" world"))),
            (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}))),
            (0, ev(json!({"choices": [], "usage": {"prompt_tokens": 12, "completion_tokens": 3}}))),
            (0, "data: [DONE]\n\n".to_string()),
        ])]);
        let (reply, pieces) = collect(&openai(&address, "stream-text"), &[]);
        let reply = reply.unwrap();
        assert_eq!(pieces.iter().map(|p| p.1.as_str()).collect::<Vec<_>>(), vec!["Hel", "lo", " world"]);
        assert!(pieces[2].2 >= pieces[0].2 + 400, "the pieces came in one lump: {:?}", pieces);
        assert_eq!((reply.text.as_str(), reply.tokens_in, reply.tokens_out, reply.stop.as_str()), ("Hello world", 12, 3, "stop"));
        assert_eq!(reply.message["content"], "Hello world");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].body["stream"], json!(true));
        assert_eq!(seen[0].body["stream_options"], json!({"include_usage": true}));
        assert!(seen[0].headers.iter().any(|h| h.starts_with("accept:") && h.contains("text/event-stream")));
    }

    #[test]
    fn a_tool_call_split_across_chunks_is_assembled_and_the_thinking_is_kept() {
        let call = |index: u64, id: Option<&str>, name: Option<&str>, args: &str| {
            let mut c = json!({"index": index, "function": {"arguments": args}});
            if let Some(id) = id { c["id"] = json!(id); c["type"] = json!("function"); }
            if let Some(name) = name { c["function"]["name"] = json!(name); }
            ev(json!({"choices": [{"delta": {"tool_calls": [c]}}]}))
        };
        let (address, _) = fake::serve_stream(vec![(200, "text/event-stream", vec![
            (0, ev(json!({"choices": [{"delta": {"reasoning_content": "I should read "}}]}))),
            (0, ev(json!({"choices": [{"delta": {"reasoning_content": "the file."}}]}))),
            (0, ev(delta("Reading."))),
            (0, call(0, Some("call_a"), Some("read"), "")),
            (0, call(0, None, None, "{\"pa")),
            (0, call(1, Some("call_b"), Some("tree"), "{}")),
            (0, call(0, None, None, "th\": \"src/a.rs\"}")),
            (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 40, "completion_tokens": 9}}))),
            (0, "data: [DONE]\n\n".to_string()),
        ])]);
        let tools = vec![json!({"name": "read", "description": "", "inputSchema": {"type": "object"}})];
        let (reply, pieces) = collect(&openai(&address, "stream-tools"), &tools);
        let reply = reply.unwrap();
        assert_eq!(reply.calls.len(), 2);
        assert_eq!((reply.calls[0].id.as_str(), reply.calls[0].name.as_str(), reply.calls[0].args.clone()), ("call_a", "read", json!({"path": "src/a.rs"})));
        assert_eq!((reply.calls[1].id.as_str(), reply.calls[1].name.as_str(), reply.calls[1].args.clone()), ("call_b", "tree", json!({})));
        assert_eq!((reply.text.as_str(), reply.stop.as_str(), reply.tokens_in), ("Reading.", "tool_calls", 40));
        assert_eq!(reply.message["tool_calls"][0]["function"]["arguments"], "{\"path\": \"src/a.rs\"}");
        assert_eq!(reply.message["reasoning_content"], "I should read the file.");
        assert_eq!(pieces.iter().filter(|p| p.0).map(|p| p.1.as_str()).collect::<String>(), "I should read the file.");
        assert_eq!(pieces.iter().filter(|p| !p.0).map(|p| p.1.as_str()).collect::<String>(), "Reading.");
    }

    #[test]
    fn an_error_event_in_the_middle_ends_the_call_and_a_cut_connection_is_no_answer() {
        let (address, _) = fake::serve_stream(vec![
            (200, "text/event-stream", vec![
                (0, ev(delta("Part one"))),
                (0, ev(json!({"error": {"message": "the upstream model is overloaded", "type": "overloaded_error"}}))),
            ]),
            (200, "text/event-stream", vec![(0, ev(delta("Half an ans")))]),
        ]);
        let (reply, pieces) = collect(&openai(&address, "stream-error"), &[]);
        let err = reply.err().unwrap();
        assert!(err.contains("overloaded") && err.contains("inside the stream"), "{}", err);
        assert_eq!(pieces[0].1, "Part one");
        let (reply, pieces) = collect(&openai(&address, "stream-error"), &[]);
        let err = reply.err().unwrap();
        assert!(err.contains("before the answer was complete"), "{}", err);
        assert_eq!(pieces.len(), 1);
    }

    #[test]
    fn a_server_that_ignores_stream_gives_the_plain_answer_and_a_refusal_falls_back_once() {
        let plain = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "plain answer"}}], "usage": {"prompt_tokens": 7, "completion_tokens": 2}}).to_string();
        let (address, seen) = fake::serve_stream(vec![
            (200, "application/json", vec![(0, plain.clone())]),
            (400, "application/json", vec![(0, json!({"error": {"message": "unknown field stream_options"}}).to_string())]),
            (200, "application/json", vec![(0, plain.clone())]),
            (200, "application/json", vec![(0, plain.clone())]),
        ]);
        let (reply, pieces) = collect(&openai(&address, "stream-ignored"), &[]);
        let reply = reply.unwrap();
        assert_eq!((reply.text.as_str(), reply.tokens_in), ("plain answer", 7));
        assert!(pieces.is_empty());
        let (reply, pieces) = collect(&openai(&address, "stream-refused"), &[]);
        assert_eq!(reply.unwrap().text, "plain answer");
        assert!(pieces.is_empty());
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 3);
            assert_eq!(seen[1].body["stream"], json!(true));
            assert!(seen[2].body.get("stream").is_none() && seen[2].body.get("stream_options").is_none(), "{}", seen[2].body);
        }
        // the refusal is remembered: the next request is the plain one from the start
        let (reply, _) = collect(&openai(&address, "stream-refused"), &[]);
        assert_eq!(reply.unwrap().text, "plain answer");
        assert!(seen.lock().unwrap()[3].body.get("stream").is_none());
        // and the setting "stream": false does the same for a model that streams fine
        let (address, seen) = fake::serve_stream(vec![(200, "application/json", vec![(0, plain)])]);
        let mut model = openai(&address, "stream-off");
        model["stream"] = json!(false);
        assert_eq!(collect(&model, &[]).0.unwrap().text, "plain answer");
        assert!(seen.lock().unwrap()[0].body.get("stream").is_none());
    }

    #[test]
    fn a_stream_that_goes_silent_ends_at_the_timeout_and_a_stop_ends_it_at_once() {
        let (address, _) = fake::serve_stream(vec![(200, "text/event-stream", vec![(0, ev(delta("Start"))), (3500, ev(delta("late")))])]);
        let mut model = openai(&address, "stream-silent");
        model["timeout"] = json!(1);
        let began = Instant::now();
        let (reply, pieces) = collect(&model, &[]);
        let err = reply.err().unwrap();
        assert!(err.contains("went silent for 1 seconds"), "{}", err);
        assert!(began.elapsed() < Duration::from_millis(3000) && pieces.len() == 1, "{:?}", began.elapsed());
        // the stop flag: set from the callback of the first piece
        let (address, _) = fake::serve_stream(vec![(200, "text/event-stream", vec![(0, ev(delta("Start"))), (3500, ev(delta("late")))])]);
        let model = openai(&address, "stream-stop");
        let cancel = AtomicBool::new(false);
        let began = Instant::now();
        let reply = chat_stream(&model, "", &hello(), &[], Some(&cancel), Some(&mut |_: Piece| cancel.store(true, Ordering::SeqCst)));
        assert_eq!(reply.err().as_deref(), Some("stopped"));
        assert!(began.elapsed() < Duration::from_millis(2000), "{:?}", began.elapsed());
    }

    #[test]
    fn the_messages_api_stream_gives_text_thinking_a_split_tool_call_and_both_usage_counts() {
        let e = |name: &str, v: Value| format!("event: {}\ndata: {}\n\n", name, v);
        let (address, seen) = fake::serve_stream(vec![(200, "text/event-stream", vec![
            (0, e("message_start", json!({"type": "message_start", "message": {"id": "m1", "role": "assistant", "content": [], "usage": {"input_tokens": 25, "cache_read_input_tokens": 5, "output_tokens": 1}}}))),
            (0, e("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}))),
            (0, e("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Let me look."}}))),
            (0, e("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig-1"}}))),
            (0, e("content_block_stop", json!({"type": "content_block_stop", "index": 0}))),
            (0, e("ping", json!({"type": "ping"}))),
            (0, e("content_block_start", json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}))),
            (0, e("content_block_delta", json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "I read "}}))),
            (0, e("content_block_delta", json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "it."}}))),
            (0, e("content_block_stop", json!({"type": "content_block_stop", "index": 1}))),
            (0, e("content_block_start", json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}}))),
            (0, e("content_block_delta", json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": ""}}))),
            (0, e("content_block_delta", json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"path\": \"src/"}}))),
            (0, e("content_block_delta", json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "main.rs\"}"}}))),
            (0, e("content_block_stop", json!({"type": "content_block_stop", "index": 2}))),
            (0, e("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 31}}))),
            (0, e("message_stop", json!({"type": "message_stop"}))),
        ])]);
        let tools = vec![json!({"name": "read", "description": "", "inputSchema": {"type": "object"}})];
        let (reply, pieces) = collect(&claude(&address, "claude-3-5-sonnet"), &tools);
        let reply = reply.unwrap();
        assert_eq!((reply.text.as_str(), reply.stop.as_str(), reply.tokens_in, reply.tokens_out), ("I read it.", "tool_use", 30, 31));
        assert_eq!(reply.calls.len(), 1);
        assert_eq!((reply.calls[0].id.as_str(), reply.calls[0].args.clone()), ("toolu_1", json!({"path": "src/main.rs"})));
        let blocks = reply.message["content"].as_array().unwrap();
        assert_eq!(blocks[0], json!({"type": "thinking", "thinking": "Let me look.", "signature": "sig-1"}));
        assert_eq!(blocks[2]["input"], json!({"path": "src/main.rs"}));
        assert_eq!(pieces.iter().map(|p| (p.0, p.1.as_str())).collect::<Vec<_>>(), vec![(true, "Let me look."), (false, "I read "), (false, "it.")]);
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].path, "/v1/messages");
        assert_eq!(seen[0].body["stream"], json!(true));
        assert!(seen[0].body.get("stream_options").is_none());
    }

    #[test]
    fn the_messages_api_error_event_ends_the_call() {
        let e = |name: &str, v: Value| format!("event: {}\ndata: {}\n\n", name, v);
        let (address, _) = fake::serve_stream(vec![(200, "text/event-stream", vec![
            (0, e("message_start", json!({"type": "message_start", "message": {"usage": {"input_tokens": 3}}}))),
            (0, e("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}))),
            (0, e("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Half"}}))),
            (0, e("error", json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}))),
        ])]);
        let (reply, pieces) = collect(&claude(&address, "claude-3-5-sonnet"), &[]);
        let err = reply.err().unwrap();
        assert!(err.contains("Overloaded") && err.contains("overloaded_error"), "{}", err);
        assert_eq!(pieces.len(), 1);
    }

    #[test]
    fn the_tool_loop_streams_the_text_of_every_round_and_counts_the_usage_of_all() {
        let call = ev(json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "tree", "arguments": "{}"}}]}}]}));
        let (address, seen) = fake::serve_stream(vec![
            (200, "text/event-stream", vec![
                (0, ev(delta("Looking."))), (0, call),
                (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}))),
                (0, ev(json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}))), (0, "data: [DONE]\n\n".to_string())]),
            (200, "text/event-stream", vec![
                (0, ev(delta("Two "))), (0, ev(delta("files."))),
                (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}))),
                (0, ev(json!({"choices": [], "usage": {"prompt_tokens": 30, "completion_tokens": 4}}))), (0, "data: [DONE]\n\n".to_string())]),
        ]);
        let model = openai(&address, "stream-loop");
        let tools = vec![json!({"name": "tree", "description": "", "inputSchema": {"type": "object"}})];
        let mut history = hello();
        let (mut usage, mut texts, mut text_pieces) = (Usage::default(), Vec::new(), Vec::new());
        let answer = run_loop_stream(&model, "", &mut history, &tools, 4, None, &mut usage, &mut |_| None, &mut || None,
                                     &mut |_| ("a.rs b.rs".to_string(), true), &mut |t| texts.push(t.to_string()),
                                     Some(&mut |p: Piece| if let Piece::Text(t) = p { text_pieces.push(t.to_string()) })).unwrap();
        assert_eq!(answer, "Two files.");
        assert_eq!(texts, vec!["Looking."]);
        assert_eq!(text_pieces, vec!["Looking.", "Two ", "files."]);
        assert_eq!((usage.tokens_in, usage.tokens_out, usage.steps, usage.max_in), (40, 6, 1, 30));
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(history.last().unwrap()["content"], "Two files.");
    }
}
