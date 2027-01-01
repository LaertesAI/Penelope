//! Streamed answers of the two wire formats (`stream: true`, server-sent events). A worker thread reads the events and
//! builds the same JSON a plain answer has, so `llm::chat_stream` parses one shape. The caller's thread gets the pieces
//! of text and thinking while they arrive and watches the cancel flag every 50 ms, so a stop ends the wait at once.
//!
//! Failure rules: a refused request (status 400, 405, 415, 422, 501) is reported as `Outcome::Refused` with the body of
//! the answer, and the caller decides whether the endpoint cannot stream or the request is wrong. 429 and 5xx before
//! the first event are tried again twice, as in the plain path. An error event, a cut connection or silence after the
//! first event ends the call with an error, because the pieces are on the screen already and a second request would
//! write them twice. A stream that breaks off reports the tokens it counted so far as `Piece::Usage`.

use serde_json::{json, Value};
use std::io::{BufRead, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// One piece of an answer while it is written.
pub enum Piece<'a> {
    Text(&'a str),
    Thinking(&'a str),
    /// The tokens of a stream that ended with an error, so the cost and the budget count what was spent.
    Usage { tokens_in: u64, tokens_out: u64, estimated: bool },
}

#[derive(Debug)]
pub enum Outcome {
    /// The answer in the shape of a plain answer of the format.
    Answer(Value),
    /// The endpoint answered the streamed request with a client error. The body is what it said.
    Refused(String),
}

enum Msg {
    Piece(bool, String),
    Usage(u64, u64, bool),
    End(Result<Outcome, String>),
}

/// The whole stream may last this many times the idle limit of the setting `timeout`, capped at `STREAM_MAX_WALL_SECS`.
const DEADLINE_FACTOR: u64 = 6;
/// Hard ceiling (seconds) for silence without any real content/thinking/usage piece (ignores empty SSE keepalives).
const STREAM_IDLE_CAP_SECS: u64 = 120;
/// Hard wall-clock ceiling (seconds) for a single streamed LLM call so a slow/stalled provider never hangs 30+ minutes.
const STREAM_MAX_WALL_SECS: u64 = 900;
/// One line of a stream may be this long.
const LINE_MAX: usize = 1 << 20;
/// A body that is no stream may be this long.
const BODY_MAX: usize = 32 << 20;

/// The abort flag and the deadline of one request, checked between reads.
struct Guard<'a> {
    started: Instant,
    seconds: u64,
    abort: &'a AtomicBool,
}

impl Guard<'_> {
    /// How many seconds the whole stream may last.
    fn limit(&self) -> u64 {
        self.seconds.max(1).saturating_mul(DEADLINE_FACTOR).min(STREAM_MAX_WALL_SECS)
    }

    fn check(&self, url: &str) -> Result<(), String> {
        if self.abort.load(Ordering::SeqCst) {
            return Err("stopped".to_string());
        }
        let limit = self.limit();
        if self.started.elapsed() > Duration::from_secs(limit) {
            return Err(format!("the answer of {} ran longer than {} seconds and was cut", url, limit));
        }
        Ok(())
    }
}

/// An id for a tool call the provider sent without one. It repeats neither within a process nor across processes, so
/// two rounds of one history never hold the same id (the Messages API refuses a history with equal tool_use ids).
pub fn fresh_call_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("call_{:x}_{}", nanos, NEXT.fetch_add(1, Ordering::SeqCst))
}

/// The content idle limit of one request. `idle_override` is the setting `stream_idle_timeout` of the model; without it
/// (or with 0) the limit is `seconds`, at most `STREAM_IDLE_CAP_SECS`. A silent socket is still cut by the read timeout
/// of `net::agent_stream`, so a longer override counts for streams that keep sending keepalives.
fn content_idle_limit(seconds: u64, idle_override: Option<u64>) -> Duration {
    let limit = match idle_override {
        Some(own) if own > 0 => own.min(STREAM_MAX_WALL_SECS),
        _ => seconds.clamp(1, STREAM_IDLE_CAP_SECS),
    };
    Duration::from_secs(limit)
}

#[allow(clippy::too_many_arguments)]
pub fn run(url: &str, headers: &[(String, String)], body: &Value, key: &str, seconds: u64, cancel: Option<&AtomicBool>, anthropic: bool,
           on_piece: &mut dyn FnMut(Piece)) -> Result<Outcome, String> {
    run_idle(url, headers, body, key, seconds, None, cancel, anthropic, on_piece)
}

/// `run` with the content idle limit of the model.
#[allow(clippy::too_many_arguments)]
pub fn run_idle(url: &str, headers: &[(String, String)], body: &Value, key: &str, seconds: u64, idle_override: Option<u64>,
                cancel: Option<&AtomicBool>, anthropic: bool, on_piece: &mut dyn FnMut(Piece)) -> Result<Outcome, String> {
    if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
        return Err("stopped".to_string());
    }
    let idle_limit = content_idle_limit(seconds, idle_override);
    let mut retries = 0;
    loop {
        let mut sent = false;
        match run_once(url, headers, body, key, seconds, cancel, anthropic, idle_limit, &mut sent, on_piece) {
            Err(e) if !sent && retries < 2 && e.starts_with("stream stalled") => {
                retries += 1;
                if !crate::llm::sleep_cancel(1, cancel) {
                    return Err("stopped".to_string());
                }
            }
            result => return result,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_once(url: &str, headers: &[(String, String)], body: &Value, key: &str, seconds: u64, cancel: Option<&AtomicBool>, anthropic: bool,
            idle_limit: Duration, sent: &mut bool, on_piece: &mut dyn FnMut(Piece)) -> Result<Outcome, String> {
    let (tx, rx) = mpsc::channel();
    let abort = Arc::new(AtomicBool::new(false));
    let prompt = body.to_string().chars().count() as u64 / 4;
    let (url_w, headers_w, body_w, key_w, abort_w) = (url.to_string(), headers.to_vec(), body.clone(), key.to_string(), abort.clone());
    std::thread::spawn(move || {
        let end = worker(&url_w, &headers_w, &body_w, &key_w, seconds, &abort_w, anthropic, prompt, &tx);
        let _ = tx.send(Msg::End(end));
    });
    let mut last_content = Instant::now();
    loop {
        if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
            abort.store(true, Ordering::SeqCst);
            return Err("stopped".to_string());
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Msg::Piece(false, s)) => { last_content = Instant::now(); *sent = true; on_piece(Piece::Text(&s)); }
            Ok(Msg::Piece(true, s)) => { last_content = Instant::now(); *sent = true; on_piece(Piece::Thinking(&s)); }
            Ok(Msg::Usage(tokens_in, tokens_out, estimated)) => { last_content = Instant::now(); *sent = true; on_piece(Piece::Usage { tokens_in, tokens_out, estimated }); }
            Ok(Msg::End(result)) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last_content.elapsed() >= idle_limit {
                    abort.store(true, Ordering::SeqCst);
                    return Err(format!("stream stalled: {} went silent for {} seconds (timed out)", url, idle_limit.as_secs()));
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(format!("no answer from {}", url)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn worker(url: &str, headers: &[(String, String)], body: &Value, key: &str, seconds: u64, abort: &AtomicBool, anthropic: bool, prompt: u64,
          tx: &mpsc::Sender<Msg>) -> Result<Outcome, String> {
    let guard = Guard { started: Instant::now(), seconds, abort };
    let mut wait = 2;
    for attempt in 0..3 {
        guard.check(url)?;
        let mut req = crate::net::agent_stream(seconds).post(url).set("accept", "text/event-stream");
        for (name, value) in headers {
            req = req.set(name, value);
        }
        let resp = match req.send_json(body.clone()) {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => {
                let cleaned = crate::llm::scrub(&e.to_string(), key);
                if attempt < 2 && crate::llm::is_transient_transport(&cleaned) {
                    if attempt > 0 && !crate::llm::sleep_cancel(1, Some(abort)) {
                        return Err("stopped".to_string());
                    }
                    continue;
                }
                return Err(format!("no answer from {}: {}", url, cleaned));
            }
        };
        let status = resp.status();
        let reason = crate::cloud::observe(url, &|n| resp.header(n).map(str::to_string));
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
                let text = read_body(resp.into_reader(), &guard, url)?;
                let text = crate::llm::scrub(&text, key);
                if !text.trim_start().starts_with("data:") && !text.trim_start().starts_with("event:") {
                    return serde_json::from_str(&text).map(Outcome::Answer).map_err(|_| format!("{} answered with text that is no JSON", url));
                }
                Box::new(std::io::Cursor::new(text.into_bytes()))
            };
            return read_events(&mut *reader, url, key, &guard, anthropic, prompt, tx).map(Outcome::Answer);
        }
        let retry_after = resp.header("retry-after").and_then(|s| s.parse::<u64>().ok());
        let text = crate::llm::scrub(&read_body(resp.into_reader(), &guard, url).unwrap_or_default(), key);
        if let Some(said) = crate::cloud::hard_refusal(url, status, reason.as_deref(), &text) {
            return Err(said);          // quota, spending limit or policy: the same on every try, so no second request
        }
        if matches!(status, 400 | 405 | 415 | 422 | 501) {
            return Ok(Outcome::Refused(text));
        }
        if (status == 429 || status >= 500) && attempt < 2 && !crate::llm::quota_used_up(status, &text) {
            if !crate::llm::sleep_cancel(retry_after.unwrap_or(wait).min(20), Some(abort)) {
                return Err("stopped".to_string());
            }
            wait *= 3;
            continue;
        }
        return Err(crate::llm::status_error(url, status, &text));
    }
    Err(format!("{} gave no answer in 3 tries", url))
}

/// A whole body as text, read in pieces so the abort flag and the deadline count, up to `BODY_MAX` bytes.
fn read_body(mut reader: impl Read, guard: &Guard, url: &str) -> Result<String, String> {
    let (mut all, mut buf) = (Vec::new(), [0u8; 16 * 1024]);
    loop {
        guard.check(url)?;
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) =>
                return Err(format!("the answer of {} went silent for {} seconds", url, guard.seconds)),
            Err(e) => return Err(format!("the answer of {} could not be read: {}", url, e)),
        };
        if n == 0 {
            return Ok(String::from_utf8_lossy(&all).to_string());
        }
        all.extend_from_slice(&buf[..n]);
        if all.len() > BODY_MAX {
            return Err(format!("the answer of {} is longer than {} MiB and was cut", url, BODY_MAX >> 20));
        }
    }
}

/// One line without its break, at most `LINE_MAX` bytes. Bytes that are no UTF-8 become U+FFFD. Returns false at the end.
fn read_line(reader: &mut dyn BufRead, line: &mut String) -> std::io::Result<bool> {
    let mut bytes = Vec::new();
    let mut any = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        any = true;
        let (used, done) = match buf.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (buf.len(), false),
        };
        bytes.extend_from_slice(&buf[..used]);
        reader.consume(used);
        if bytes.len() > LINE_MAX {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "line too long"));
        }
        if done {
            break;
        }
    }
    *line = String::from_utf8_lossy(&bytes).trim_end_matches(['\r', '\n']).to_string();
    Ok(any)
}

/// Reads events until the stream ends and returns the assembled answer. An error sends the tokens counted so far first.
fn read_events(reader: &mut dyn BufRead, url: &str, key: &str, guard: &Guard, anthropic: bool, prompt: u64, tx: &mpsc::Sender<Msg>) -> Result<Value, String> {
    let mut open = OpenAi::default();
    let mut claude = Claude::default();
    let result = read_inner(reader, url, key, guard, anthropic, tx, &mut open, &mut claude);
    let counted = if anthropic { claude.started.then(|| claude.tokens(prompt)) } else { open.any.then(|| open.tokens(prompt)) };
    let answer = result.and_then(|()| if anthropic { claude.finish(prompt) } else { open.finish(prompt) });
    if let (Err(_), Some((tokens_in, tokens_out, estimated))) = (&answer, counted) {
        let _ = tx.send(Msg::Usage(tokens_in, tokens_out, estimated));
    }
    answer
}

#[allow(clippy::too_many_arguments)]
fn read_inner(reader: &mut dyn BufRead, url: &str, key: &str, guard: &Guard, anthropic: bool, tx: &mpsc::Sender<Msg>, open: &mut OpenAi, claude: &mut Claude) -> Result<(), String> {
    let mut emit = |thinking: bool, s: &str| -> Result<(), String> {
        if s.is_empty() {
            return Ok(());
        }
        tx.send(Msg::Piece(thinking, s.to_string())).map_err(|_| "stopped".to_string())
    };
    let mut data = String::new();
    let mut line = String::new();
    let mut ended = false;
    loop {
        guard.check(url)?;
        let more = match read_line(reader, &mut line) {
            Ok(more) => more,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) =>
                return Err(format!("the stream of {} went silent for {} seconds", url, guard.seconds)),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData && e.to_string() == "line too long" =>
                return Err(format!("the stream of {} sent a line longer than {} MiB and was cut", url, LINE_MAX >> 20)),
            Err(e) => return Err(format!("the stream of {} broke off: {}", url, crate::llm::scrub(&e.to_string(), key))),
        };
        if more && !line.is_empty() {
            if let Some(rest) = line.strip_prefix("data:") {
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
        if ended || !more || (anthropic && claude.stopped) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod idle_limit_tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    #[test]
    fn the_override_replaces_the_default_idle_limit() {
        assert_eq!(content_idle_limit(30, None), Duration::from_secs(30));
        assert_eq!(content_idle_limit(300, Some(0)), Duration::from_secs(120));
        assert_eq!(content_idle_limit(300, Some(1)), Duration::from_secs(1));
    }

    #[test]
    fn one_call_never_runs_longer_than_900_seconds() {
        let abort = AtomicBool::new(false);
        let guard = Guard { started: Instant::now(), seconds: 10_000, abort: &abort };
        assert_eq!(guard.limit(), 900);
    }

    #[test]
    fn a_short_override_cuts_a_stream_of_keepalives() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n: keep-alive\n\n");
                std::thread::sleep(Duration::from_secs(3));
            }
        });
        let err = run_idle(&url, &[], &json!({"stream": true}), "", 30, Some(1), None, false, &mut |_: Piece| {}).unwrap_err();
        assert!(err.starts_with("stream stalled"), "{}", err);
        assert!(err.contains("for 1 seconds"), "{}", err);
    }
}

#[cfg(test)]
mod stall_tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    #[test]
    fn a_stream_with_only_keepalives_is_cut_as_stalled() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n: keep-alive\n\n");
                std::thread::sleep(Duration::from_secs(3));
            }
        });
        let mut seen = 0;
        let err = run(&url, &[], &json!({"stream": true}), "", 1, None, false, &mut |_: Piece| seen += 1).unwrap_err();
        assert!(err.starts_with("stream stalled") || err.contains("went silent"), "{err}");
        assert_eq!(seen, 0);
    }

    #[test]
    fn the_stream_deadline_is_capped_at_900_seconds() {
        let abort = AtomicBool::new(false);
        let late = Guard { started: Instant::now() - Duration::from_secs(901), seconds: 1000, abort: &abort };
        assert!(late.check("u").is_err());
        let fresh = Guard { started: Instant::now(), seconds: 1000, abort: &abort };
        assert!(fresh.check("u").is_ok());
    }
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
    /// id, name and the arguments text of every call, in the order they started, with the index the provider gave them.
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
            // The last call with this index takes the chunk, unless the chunk starts another call: some providers give
            // every parallel call the index 0 and tell them apart by their ids.
            let at = match self.indexes.iter().rposition(|i| *i == index) {
                Some(at) if id.is_empty() || self.calls[at].0.is_empty() || self.calls[at].0 == id => at,
                _ => {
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

    /// Tokens in and out, and whether they are estimates (the provider sent no usage).
    fn tokens(&self, prompt: u64) -> (u64, u64, bool) {
        if self.usage.is_object() {
            return (self.usage["prompt_tokens"].as_u64().unwrap_or(0), self.usage["completion_tokens"].as_u64().unwrap_or(0), false);
        }
        let chars = self.text.chars().count() + self.thinking.chars().count() + self.calls.iter().map(|c| c.1.chars().count() + c.2.chars().count()).sum::<usize>();
        (prompt, chars as u64 / 4, true)
    }

    fn finish(self, prompt: u64) -> Result<Value, String> {
        if !self.any {
            return Err("the stream ended without an answer".to_string());
        }
        if self.finish.is_empty() {
            return Err("the stream ended before the answer was complete (no finish reason). Nothing was kept of it.".to_string());
        }
        let (tokens_in, tokens_out, estimated) = self.tokens(prompt);
        let mut message = json!({"role": "assistant", "content": if self.text.is_empty() { Value::Null } else { json!(self.text) }});
        if !self.thinking.is_empty() {
            message["reasoning_content"] = json!(self.thinking);          // DeepSeek wants it back in the next request
        }
        if !self.calls.is_empty() {
            message["tool_calls"] = self.calls.iter().map(|(id, name, args)| json!({
                "id": if id.is_empty() { fresh_call_id() } else { id.clone() }, "type": "function", "function": {"name": name, "arguments": args}})).collect();
        }
        let mut out = json!({"choices": [{"message": message, "finish_reason": self.finish}],
                             "usage": {"prompt_tokens": tokens_in, "completion_tokens": tokens_out}});
        if estimated {
            out["usage"]["estimated"] = json!(true);
        }
        // The cache counts of the provider pass through: DeepSeek `prompt_cache_hit_tokens`, OpenAI `prompt_tokens_details`.
        if let Some(hit) = self.usage["prompt_cache_hit_tokens"].as_u64() {
            out["usage"]["prompt_cache_hit_tokens"] = json!(hit);
        }
        if let Some(hit) = self.usage["prompt_tokens_details"]["cached_tokens"].as_u64() {
            out["usage"]["prompt_tokens_details"] = json!({"cached_tokens": hit});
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
    /// True once `message_delta` gave the count of output tokens (`message_start` holds only a first guess).
    counted: bool,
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
                        if let Some(Value::String(s)) = block.get_mut("text") {
                            s.push_str(t);
                        } else {
                            block["text"] = json!(t);
                        }
                        emit(false, t)?;
                    }
                    "thinking_delta" => {
                        let t = d["thinking"].as_str().unwrap_or("");
                        if let Some(Value::String(s)) = block.get_mut("thinking") {
                            s.push_str(t);
                        } else {
                            block["thinking"] = json!(t);
                        }
                        emit(true, t)?;
                    }
                    "signature_delta" => {
                        let sig = d["signature"].as_str().unwrap_or("");
                        if let Some(Value::String(s)) = block.get_mut("signature") {
                            s.push_str(sig);
                        } else {
                            block["signature"] = json!(sig);
                        }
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
                    self.counted = self.counted || u.contains_key("output_tokens");
                }
            }
            "message_stop" => self.stopped = true,
            _ => {}          // ping and event types of a later version
        }
        Ok(())
    }

    /// Tokens in and out, and whether one of them is an estimate.
    fn tokens(&self, prompt: u64) -> (u64, u64, bool) {
        let seen = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"].iter().map(|k| self.usage.get(*k).and_then(Value::as_u64).unwrap_or(0)).sum::<u64>();
        let chars: usize = self.blocks.iter().map(|(_, b, partial)| {
            b["text"].as_str().map(|t| t.chars().count()).unwrap_or(0) + b["thinking"].as_str().map(|t| t.chars().count()).unwrap_or(0) + partial.chars().count()
        }).sum();
        let (tokens_in, in_estimated) = if seen > 0 { (seen, false) } else { (prompt, true) };
        let (tokens_out, out_estimated) = if self.counted { (self.usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0), false) } else { (chars as u64 / 4, true) };
        (tokens_in, tokens_out, in_estimated || out_estimated)
    }

    fn finish(self, prompt: u64) -> Result<Value, String> {
        if !self.started && self.blocks.is_empty() {
            return Err("the stream ended without an answer".to_string());
        }
        if !self.stopped && self.stop.is_empty() {
            return Err("the stream ended before the answer was complete (no message_stop). Nothing was kept of it.".to_string());
        }
        let (tokens_in, tokens_out, estimated) = self.tokens(prompt);
        let mut usage = self.usage.clone();
        if estimated {
            if ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"].iter().all(|k| usage.get(*k).and_then(Value::as_u64).unwrap_or(0) == 0) {
                usage.insert("input_tokens".to_string(), json!(tokens_in));
            }
            usage.insert("output_tokens".to_string(), json!(tokens_out));
            usage.insert("estimated".to_string(), json!(true));
        }
        let blocks: Vec<Value> = self.blocks.into_iter().map(|(_, mut block, partial)| {
            if block["type"] == "tool_use" {
                // No input at all is an empty object. Text that does not parse becomes Null, which the tool loop
                // reports to the model as "no valid JSON" instead of running the tool with empty arguments.
                block["input"] = if partial.trim().is_empty() { json!({}) } else { serde_json::from_str(&partial).unwrap_or(Value::Null) };
            }
            block
        }).collect();
        let mut out = json!({"content": blocks, "usage": Value::Object(usage)});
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
            Piece::Usage { .. } => {}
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
    fn the_cache_hit_count_of_deepseek_and_openai_reaches_the_reply() {
        let (address, _) = fake::serve_stream(vec![
            (200, "text/event-stream", vec![
                (0, ev(delta("a"))),
                (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 100, "completion_tokens": 3, "prompt_cache_hit_tokens": 80, "prompt_cache_miss_tokens": 20}}))),
                (0, "data: [DONE]\n\n".to_string()),
            ]),
            (200, "text/event-stream", vec![
                (0, ev(delta("b"))),
                (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 50, "completion_tokens": 3, "prompt_tokens_details": {"cached_tokens": 30}}}))),
                (0, "data: [DONE]\n\n".to_string()),
            ]),
        ]);
        let (reply, _) = collect(&openai(&address, "stream-cache"), &[]);
        let reply = reply.unwrap();
        assert_eq!((reply.tokens_in, reply.cached), (100, 80));
        let (reply, _) = collect(&openai(&address, "stream-cache"), &[]);
        let reply = reply.unwrap();
        assert_eq!((reply.tokens_in, reply.cached), (50, 30));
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

    fn call_chunk(index: u64, id: Option<&str>, name: Option<&str>, args: &str) -> String {
        let mut c = json!({"index": index, "function": {"arguments": args}});
        if let Some(id) = id { c["id"] = json!(id); c["type"] = json!("function"); }
        if let Some(name) = name { c["function"]["name"] = json!(name); }
        ev(json!({"choices": [{"delta": {"tool_calls": [c]}}]}))
    }

    #[test]
    fn a_client_error_for_another_reason_returns_the_real_error_and_the_endpoint_keeps_streaming() {
        let bad = json!({"error": {"message": "maximum context length is 8192 tokens"}}).to_string();
        let (address, seen) = fake::serve_stream(vec![
            (400, "application/json", vec![(0, bad.clone())]),
            (400, "application/json", vec![(0, bad)]),
            (200, "text/event-stream", vec![(0, ev(delta("fine"))), (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}))), (0, "data: [DONE]\n\n".to_string())]),
        ]);
        let model = openai(&address, "stream-real-error");
        let err = collect(&model, &[]).0.err().unwrap();
        assert!(err.contains("maximum context length") && err.contains("status 400"), "{}", err);
        let (reply, pieces) = collect(&model, &[]);
        assert_eq!(reply.unwrap().text, "fine");
        assert_eq!(pieces.len(), 1);
        let seen = seen.lock().unwrap();
        assert_eq!(seen[2].body["stream"], json!(true), "the endpoint was marked as unable to stream by an unrelated error");
    }

    #[test]
    fn parallel_calls_that_all_carry_index_zero_stay_apart_by_their_ids() {
        let (address, _) = fake::serve_stream(vec![(200, "text/event-stream", vec![
            (0, call_chunk(0, Some("call_a"), Some("read"), "")),
            (0, call_chunk(0, None, None, "{\"path\": \"a.rs\"}")),
            (0, call_chunk(0, Some("call_b"), Some("tree"), "")),
            (0, call_chunk(0, None, None, "{}")),
            (0, call_chunk(0, Some("call_c"), Some("read"), "{\"path\": \"c.rs\"}")),
            (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}))),
            (0, "data: [DONE]\n\n".to_string()),
        ])]);
        let reply = collect(&openai(&address, "stream-index-zero"), &[]).0.unwrap();
        let got: Vec<(String, String, Value)> = reply.calls.iter().map(|c| (c.id.clone(), c.name.clone(), c.args.clone())).collect();
        assert_eq!(got, vec![("call_a".to_string(), "read".to_string(), json!({"path": "a.rs"})), ("call_b".to_string(), "tree".to_string(), json!({})),
                             ("call_c".to_string(), "read".to_string(), json!({"path": "c.rs"}))]);
    }

    #[test]
    fn a_stream_without_usage_is_estimated_and_a_cut_stream_keeps_the_tokens_it_counted() {
        let words = "word ".repeat(100);          // 500 characters
        let (address, _) = fake::serve_stream(vec![
            (200, "text/event-stream", vec![(0, ev(delta(&words))), (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}))), (0, "data: [DONE]\n\n".to_string())]),
            (200, "text/event-stream", vec![(0, ev(delta(&words)))]),
            (200, "text/event-stream", vec![(0, ev(delta(&words))), (0, ev(json!({"choices": [], "usage": {"prompt_tokens": 90, "completion_tokens": 40}})))]),
        ]);
        let reply = collect(&openai(&address, "stream-no-usage"), &[]).0.unwrap();
        assert!(reply.estimated && reply.tokens_in > 0 && reply.tokens_out == 125, "{} {}", reply.tokens_in, reply.tokens_out);
        // cut without usage: the loop counts an estimate
        let model = openai(&address, "stream-cut");
        let (mut usage, mut history) = (Usage::default(), hello());
        let err = run_loop_stream(&model, "", &mut history, &[], 2, None, &mut usage, &mut |_| None, &mut || None, &mut |_| (String::new(), true), &mut |_| {}, Some(&mut |_: Piece| {})).err().unwrap();
        assert!(err.contains("before the answer was complete"), "{}", err);
        assert!(usage.estimated && usage.tokens_out == 125 && usage.tokens_in > 0, "{} {} {}", usage.estimated, usage.tokens_in, usage.tokens_out);
        // cut after the usage chunk: the counted tokens stay and are no estimate
        let (mut usage, mut history) = (Usage::default(), hello());
        let _ = run_loop_stream(&model, "", &mut history, &[], 2, None, &mut usage, &mut |_| None, &mut || None, &mut |_| (String::new(), true), &mut |_| {}, Some(&mut |_: Piece| {}));
        assert_eq!((usage.tokens_in, usage.tokens_out, usage.estimated), (90, 40, false));
    }

    #[test]
    fn a_line_over_one_mebibyte_ends_the_call_with_an_error() {
        let long = format!("data: {}\n\n", "x".repeat((LINE_MAX) + 10));
        let (address, _) = fake::serve_stream(vec![(200, "text/event-stream", vec![(0, ev(delta("ok "))), (0, long)])]);
        let err = collect(&openai(&address, "stream-long-line"), &[]).0.err().unwrap();
        assert!(err.contains("longer than 1 MiB"), "{}", err);
        // a line with bytes that are no UTF-8 is read, not an error
        let mut line = String::new();
        let mut reader = std::io::Cursor::new(vec![b'd', b'a', b't', b'a', b':', b' ', 0xff, 0xfe, b'\n', b'n', b'e', b'x', b't']);
        assert!(read_line(&mut reader, &mut line).unwrap() && line.starts_with("data: ") && line.contains('\u{fffd}'));
        assert!(read_line(&mut reader, &mut line).unwrap() && line == "next");
        assert!(!read_line(&mut reader, &mut line).unwrap());
    }

    #[test]
    fn a_body_that_is_no_stream_obeys_the_abort_flag_the_deadline_and_the_size_cap() {
        let url = "http://example.test/v1";
        let flag = AtomicBool::new(false);
        let guard = Guard { started: Instant::now(), seconds: 5, abort: &flag };
        let err = read_body(std::io::repeat(b'a'), &guard, url).err().unwrap();
        assert!(err.contains("longer than 32 MiB"), "{}", err);
        assert_eq!(read_body(&b"{\"a\": 1}"[..], &guard, url).unwrap(), "{\"a\": 1}");
        flag.store(true, Ordering::SeqCst);
        assert_eq!(read_body(std::io::repeat(b'a'), &guard, url).err().as_deref(), Some("stopped"));
        flag.store(false, Ordering::SeqCst);
        let late = Guard { started: Instant::now().checked_sub(Duration::from_secs(60)).unwrap(), seconds: 5, abort: &flag };
        assert!(read_body(std::io::repeat(b'a'), &late, url).err().unwrap().contains("ran longer than 30 seconds"));
    }

    #[test]
    fn a_tool_input_that_does_not_parse_reaches_the_loop_as_null_and_the_history_keeps_an_object() {
        let e = |name: &str, v: Value| format!("event: {}\ndata: {}\n\n", name, v);
        let (address, _) = fake::serve_stream(vec![(200, "text/event-stream", vec![
            (0, e("message_start", json!({"type": "message_start", "message": {"usage": {"input_tokens": 3}}}))),
            (0, e("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_9", "name": "read", "input": {}}}))),
            (0, e("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"path\": \"src/ma"}}))),
            (0, e("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}))),
            (0, e("message_stop", json!({"type": "message_stop"}))),
        ])]);
        let reply = collect(&claude(&address, "claude-3-5-sonnet"), &[]).0.unwrap();
        assert!(reply.calls[0].args.is_null());
        assert_eq!(reply.message["content"][0]["input"], json!({}));
    }

    #[test]
    fn a_call_without_an_id_gets_an_id_that_no_other_round_has() {
        let chunks = || vec![(0, ev(json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"name": "tree", "arguments": "{}"}}]}}]}))),
                             (0, ev(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}))), (0, "data: [DONE]\n\n".to_string())];
        let (address, _) = fake::serve_stream(vec![(200, "text/event-stream", chunks()), (200, "text/event-stream", chunks())]);
        let model = openai(&address, "stream-ids");
        let a = collect(&model, &[]).0.unwrap().calls[0].id.clone();
        let b = collect(&model, &[]).0.unwrap().calls[0].id.clone();
        assert!(a.starts_with("call_") && b.starts_with("call_") && a != b, "{} {}", a, b);
        let ids: std::collections::HashSet<String> = (0..2000).map(|_| fresh_call_id()).collect();
        assert_eq!(ids.len(), 2000);
    }

    #[test]
    fn text_before_a_paused_turn_is_a_finished_block_of_its_own() {
        let round = |text: &str, finish: &str| (200, "text/event-stream", vec![(0, ev(delta(text))), (0, ev(json!({"choices": [{"delta": {}, "finish_reason": finish}]}))), (0, "data: [DONE]\n\n".to_string())]);
        let (address, _) = fake::serve_stream(vec![round("Part one.", "pause_turn"), round("Part two.", "stop")]);
        let model = openai(&address, "stream-pause");
        let (mut usage, mut history, mut blocks, mut pieces) = (Usage::default(), hello(), Vec::new(), Vec::new());
        let answer = run_loop_stream(&model, "", &mut history, &[], 4, None, &mut usage, &mut |_| None, &mut || None, &mut |_| (String::new(), true),
                                     &mut |t| blocks.push(t.to_string()), Some(&mut |p: Piece| if let Piece::Text(t) = p { pieces.push(t.to_string()) })).unwrap();
        assert_eq!((answer.as_str(), blocks, pieces), ("Part two.", vec!["Part one.".to_string()], vec!["Part one.".to_string(), "Part two.".to_string()]));
    }
}
