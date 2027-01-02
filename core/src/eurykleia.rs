//! Eurykleia, the watcher of tool calls. She checks every call before it runs, without a model and without network.
//!
//! Checks, in this order, each with a short code:
//! `E_NAME` unknown tool, `E_REQ` missing required argument, `E_TYPE` wrong JSON type, `E_EXTRA` argument not in the
//! schema, `E_FMT` value outside a format the schema or the description states (date, date-time, "City, State",
//! e-mail, URL, enum, integer range). A failed call does not run; the model reads one line such as
//! `NOT run. E_REQ path: required by read.` The third failed call of one tool in one turn ends in `E_STRIKES`, and
//! the tool stays closed for the rest of the turn, so the harness or a cluster can escalate.
//! Config `eurykleia`: `on` (default) or `off`. Counts per code go to `stats.json` under `eurykleia`.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// Failed calls of one tool after which the watcher closes it for the turn.
pub const MAX_STRIKES: usize = 6;

/// Typestate-Eurykleia (Paper 106): linear per-turn protocol state tracking read/observe preconditions.
#[derive(Debug, Default, Clone)]
pub struct ProtocolState {
    read_files: HashSet<String>,
    screen_frames: u64,
    tree_listed: bool,
}

impl ProtocolState {
    fn norm_path(p: &str) -> String {
        let s = p.trim().replace('\\', "/");
        let s = s.trim_start_matches("./").trim_end_matches('/');
        s.to_string()
    }

    pub fn record_success(&mut self, tool: &str, args: &Value) {
        match tool {
            "read" | "outline" => {
                if let Some(p) = args["path"].as_str().filter(|s| !s.trim().is_empty()) {
                    self.read_files.insert(Self::norm_path(p));
                }
            }
            "tree" => {
                self.tree_listed = true;
            }
            "screen" => {
                let act = args["action"].as_str().unwrap_or("view");
                if matches!(act, "view" | "capture" | "snap" | "state" | "inspect" | "observe") {
                    self.screen_frames += 1;
                }
            }
            _ => {}
        }
    }

    pub fn has_read(&self, path: &str) -> bool {
        self.read_files.contains(&Self::norm_path(path))
    }

    pub fn screen_frames(&self) -> u64 {
        self.screen_frames
    }

    pub fn tree_listed(&self) -> bool {
        self.tree_listed
    }

    pub fn check_precondition(&self, tool: &str, args: &Value) -> Result<(), Fail> {
        match tool {
            "edit" => {
                if let Some(p) = args["path"].as_str().filter(|s| !s.trim().is_empty()) {
                    if !self.has_read(p) {
                        return Err(fail("E_STATE", "path", format!("read {} before editing it.", p)));
                    }
                }
            }
            "screen" => {
                let act = args["action"].as_str().unwrap_or("");
                if matches!(act, "click" | "double_click" | "right_click" | "type" | "drag") && self.screen_frames == 0 {
                    return Err(fail("E_STATE", "action", format!("observe the screen before running {}.", act)));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

thread_local! {
    /// Failed calls per tool name in the current user turn on this thread.
    static STRIKES: RefCell<HashMap<String, usize>> = RefCell::new(HashMap::new());
    /// Linear protocol state for Typestate-Eurykleia in the current user turn.
    static PROTOCOL: RefCell<ProtocolState> = RefCell::new(ProtocolState::default());
}

/// Starts a new user turn: every tool is open again and protocol state resets.
pub fn begin_turn() {
    STRIKES.with(|s| s.borrow_mut().clear());
    PROTOCOL.with(|p| *p.borrow_mut() = ProtocolState::default());
}

/// Runs `f` with an isolated Eurykleia strike table so scout retries never poison the caller's tool strikes (or vice versa).
pub fn with_scoped_strikes<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(HashMap<String, usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = std::mem::take(&mut self.0);
            STRIKES.with(|s| *s.borrow_mut() = prev);
        }
    }
    let saved = STRIKES.with(|s| std::mem::take(&mut *s.borrow_mut()));
    let _guard = Restore(saved);
    f()
}

/// Records a successful tool call in the current turn's Typestate-Eurykleia protocol state.
pub fn note_success(name: &str, args: &Value) {
    PROTOCOL.with(|p| p.borrow_mut().record_success(name, args));
}

pub fn typestate_enabled(ctx: &Ctx) -> bool {
    match &ctx.cfg["eurykleia_typestate"] {
        Value::Bool(b) => *b,
        Value::String(s) => matches!(s.as_str(), "on" | "true" | "yes" | "1"),
        _ => false,
    }
}

/// One failed check: the code, the argument it names and the line the model reads.
#[derive(Debug, Clone, PartialEq)]
pub struct Fail {
    pub code: &'static str,
    pub arg: String,
    pub text: String,
}

fn fail(code: &'static str, arg: &str, what: String) -> Fail {
    Fail { code, arg: arg.to_string(), text: format!("NOT run. {} {}: {}", code, arg, what) }
}

pub fn enabled(ctx: &Ctx) -> bool {
    match &ctx.cfg["eurykleia"] {
        Value::String(s) => !matches!(s.as_str(), "off" | "false" | "no" | "0"),
        Value::Bool(b) => *b,
        _ => true,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Pass {
    Req,
    Type,
    Extra,
    Fmt,
}

const PASSES: [Pass; 4] = [Pass::Req, Pass::Type, Pass::Extra, Pass::Fmt];

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn fits(kind: &str, v: &Value) -> bool {
    match kind {
        "string" => v.is_string(),
        "integer" => v.as_i64().is_some() || v.as_u64().is_some(),
        "number" => v.is_number(),
        "boolean" => v.is_boolean(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        _ => true,
    }
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() { key.to_string() } else { format!("{}.{}", path, key) }
}

/// Checks the arguments of one call against a schema. `label` names the tool in the message.
pub fn check_schema(label: &str, schema: &Value, args: &Value) -> Result<(), Fail> {
    let empty = json!({});
    let args = if args.is_null() { &empty } else { args };
    if !args.is_object() {
        return Err(fail("E_TYPE", "arguments", format!("expected object, got {}.", type_name(args))));
    }
    for pass in PASSES {
        walk(pass, label, schema, args, "")?;
    }
    Ok(())
}

/// An empty file and a deleted passage are normal work: `write` takes an empty text, `edit` an empty `new`.
pub(crate) fn may_be_empty(tool: &str, key: &str) -> bool {
    matches!((tool, key), ("write", "text") | ("edit" | "multi_edit", "new"))
}

fn walk(pass: Pass, label: &str, schema: &Value, value: &Value, path: &str) -> Result<(), Fail> {
    let kind = schema["type"].as_str().unwrap_or("");
    match pass {
        Pass::Type if !kind.is_empty() && !fits(kind, value) => {
            return Err(fail("E_TYPE", path, format!("expected {}, got {}.", kind, type_name(value))));
        }
        Pass::Fmt => value_format(label, schema, value, path)?,
        _ => {}
    }
    match value {
        Value::Object(obj) => {
            let props = schema["properties"].as_object();
            if pass == Pass::Req {
                for key in schema["required"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                    match obj.get(key) {
                        None | Some(Value::Null) => return Err(fail("E_REQ", &join(path, key), format!("required by {}.", label))),
                        Some(Value::String(s)) if s.is_empty() && !may_be_empty(label, key) => return Err(fail("E_REQ", &join(path, key), format!("required by {}, got an empty string.", label))),
                        _ => {}
                    }
                }
            }
            if pass == Pass::Extra {
                if let Some(props) = props {
                    if !matches!(schema["additionalProperties"], Value::Bool(true) | Value::Object(_)) {
                        for key in obj.keys() {
                            if !props.contains_key(key) {
                                return Err(fail("E_EXTRA", &join(path, key), format!("not an argument of {}.", label)));
                            }
                        }
                    }
                }
            }
            if let Some(props) = props {
                for (key, sub) in props {
                    if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
                        walk(pass, label, sub, v, &join(path, key))?;
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(sub) = schema.get("items").filter(|s| s.is_object()) {
                for (i, item) in items.iter().enumerate() {
                    walk(pass, label, sub, item, &format!("{}[{}]", path, i))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum Hint {
    Date,
    DateTime,
    City,
    Email,
    Url,
}

/// The format a property states in its schema or in its description, if any.
fn hint_of(schema: &Value) -> Option<Hint> {
    match schema["format"].as_str() {
        Some("date") => return Some(Hint::Date),
        Some("date-time") => return Some(Hint::DateTime),
        Some("email") => return Some(Hint::Email),
        Some("uri" | "url") => return Some(Hint::Url),
        _ => {}
    }
    let d = schema["description"].as_str()?.to_lowercase();
    if d.contains("yyyy-mm-ddt") || d.contains("iso 8601 date-time") || d.contains("iso date-time") || d.contains("iso datetime") {
        Some(Hint::DateTime)
    } else if d.contains("yyyy-mm-dd") {
        Some(Hint::Date)
    } else if d.contains("city, state") || d.contains("city, country") || d.contains("city and state") {
        Some(Hint::City)
    } else if d.contains("email address") || d.contains("e-mail address") {
        Some(Hint::Email)
    } else if !d.contains("path or url")
        && !d.contains("url or path")
        && !d.contains("file or url")
        && !d.contains("url or file")
        && !d.contains("path or uri")
        && !d.contains("file or uri")
        && !d.contains("attachment")
        && d.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == "url" || w == "uri")
    {
        Some(Hint::Url)
    } else {
        None
    }
}

fn value_format(label: &str, schema: &Value, value: &Value, path: &str) -> Result<(), Fail> {
    if let Some(list) = schema["enum"].as_array() {
        if !list.iter().any(|v| v == value) {
            let options = list.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect::<Vec<_>>().join(", ");
            return Err(fail("E_FMT", path, format!("expected one of {}, got {}.", options, value)));
        }
    }
    if let Some(n) = value.as_f64().filter(|_| value.is_number()) {
        if let Some(min) = schema["minimum"].as_f64() {
            if n < min {
                return Err(fail("E_FMT", path, format!("expected at least {}, got {}.", min, value)));
            }
        }
        if let Some(max) = schema["maximum"].as_f64() {
            if n > max {
                return Err(fail("E_FMT", path, format!("expected at most {}, got {}.", max, value)));
            }
        }
    }
    if let Some(s) = value.as_str().filter(|s| !s.is_empty()) {
        let hint = if label == "attachment_read" && path == "uri" {
            None
        } else {
            hint_of(schema)
        };
        let (ok, want) = match hint {
            Some(Hint::Date) => (is_date(s), "a date as YYYY-MM-DD"),
            Some(Hint::DateTime) => (is_datetime(s), "an ISO date-time such as 2026-03-01T09:30:00Z"),
            Some(Hint::City) => (is_city(s), "\"City, State\" or \"City, Country\""),
            Some(Hint::Email) => (is_email(s), "an e-mail address"),
            Some(Hint::Url) => (is_url(s), "a URL with http:// or https://"),
            None => (true, ""),
        };
        if !ok {
            return Err(fail("E_FMT", path, format!("expected {}.", want)));
        }
    }
    Ok(())
}

fn digits(s: &str, n: usize) -> Option<u32> {
    if s.len() == n && s.bytes().all(|b| b.is_ascii_digit()) { s.parse().ok() } else { None }
}

pub fn is_date(s: &str) -> bool {
    let mut p = s.split('-');
    let (Some(y), Some(m), Some(d), None) = (p.next(), p.next(), p.next(), p.next()) else { return false };
    let (Some(y), Some(m), Some(d)) = (digits(y, 4), digits(m, 2), digits(d, 2)) else { return false };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if leap { 29 } else { 28 },
        _ => return false,
    };
    (1..=days).contains(&d)
}

pub fn is_datetime(s: &str) -> bool {
    let Some((date, rest)) = s.split_once(['T', 't', ' ']) else { return false };
    if !is_date(date) {
        return false;
    }
    // Split off the zone: Z, +HH:MM, -HH:MM or +HHMM.
    let (time, zone) = match rest.find(['Z', 'z', '+', '-']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let mut t = time.split(':');
    let (Some(h), Some(mi)) = (t.next(), t.next()) else { return false };
    let sec = t.next();
    if t.next().is_some() {
        return false;
    }
    if !matches!(digits(h, 2), Some(h) if h < 24) || !matches!(digits(mi, 2), Some(m) if m < 60) {
        return false;
    }
    if let Some(sec) = sec {
        let (whole, frac) = sec.split_once('.').unwrap_or((sec, "0"));
        if !matches!(digits(whole, 2), Some(s) if s < 61) || frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    match zone {
        "" | "Z" | "z" => true,
        z => {
            let body = &z[1..];
            let (hh, mm) = match body.split_once(':') {
                Some((a, b)) => (a, b),
                None if body.len() == 4 => (&body[..2], &body[2..]),
                None => (body, "00"),
            };
            matches!(digits(hh, 2), Some(h) if h < 24) && matches!(digits(mm, 2), Some(m) if m < 60)
        }
    }
}

pub fn is_city(s: &str) -> bool {
    let parts: Vec<&str> = s.split(',').map(str::trim).collect();
    parts.len() == 2 && parts.iter().all(|p| !p.is_empty() && p.chars().any(|c| c.is_alphabetic()))
}

pub fn is_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else { return false };
    !local.is_empty() && !s.chars().any(char::is_whitespace) && !domain.contains('@') && domain.contains('.')
        && !domain.starts_with('.') && !domain.ends_with('.') && !domain.contains("..")
}

pub fn is_url(s: &str) -> bool {
    let Some((scheme, rest)) = s.split_once("://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        && !host.is_empty() && !s.chars().any(char::is_whitespace)
}

/// The schema of a tool: built in, forged for this project, or none.
fn schema_of(ctx: &Ctx, name: &str) -> Option<Value> {
    crate::spec::schema(name).or_else(|| crate::forge::schema(ctx, name))
}

/// Checks one call. Reads schemas only: no model, no network, no process.
pub fn check(ctx: &Ctx, name: &str, args: &Value) -> Result<(), Fail> {
    let Some(schema) = schema_of(ctx, name) else {
        return Err(fail("E_NAME", name, "no tool of this name.".to_string()));
    };
    check_schema(name, &schema, args)?;
    if name == "mcp_call" {
        check_mcp(ctx, args)?;
    }
    Ok(())
}

/// The schema of an MCP tool as the client holds it. A server that is not running, or a Mitos index entry without a
/// schema, is not checked here; the server itself answers then.
fn check_mcp(ctx: &Ctx, args: &Value) -> Result<(), Fail> {
    let (Some(server), Some(tool)) = (args["server"].as_str(), args["tool"].as_str()) else { return Ok(()) };
    let Some(tools) = crate::mcpclient::cached_tools(ctx, server) else { return Ok(()) };
    let Some(entry) = tools.iter().find(|t| t["name"].as_str() == Some(tool)) else {
        return Err(fail("E_NAME", "tool", format!("{} has no tool {}.", server, tool)));
    };
    let schema = if entry["inputSchema"].is_null() { &entry["input_schema"] } else { &entry["inputSchema"] };
    if !schema.is_object() || crate::mitos::is_lazy(entry) {
        return Ok(());
    }
    check_schema(&format!("{}.{}", server, tool), schema, &args["arguments"]).map_err(|f| {
        let arg = if f.arg == "arguments" { f.arg.clone() } else { join("arguments", &f.arg) };
        let text = f.text.replacen(&format!("{} {}:", f.code, f.arg), &format!("{} {}:", f.code, arg), 1);
        Fail { code: f.code, arg, text }
    })
}

/// Deterministic Levenshtein edit distance for short ASCII/UTF-8 argument keys.
pub(crate) fn levenshtein(a: &str, b: &str) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=bc.len()).collect();
    let mut curr = vec![0usize; bc.len() + 1];
    for (i, &ca) in ac.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in bc.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[bc.len()]
}

fn known_aliases(key: &str) -> &'static [&'static str] {
    match key {
        "file_path" | "filepath" | "filePath" | "file" => &["path", "file_path"],
        "path" | "folder" | "directory" => &["dir", "path", "file_path", "cwd"],
        "start" | "line" | "from" | "start_line" => &["offset"],
        "count" | "n" | "max" | "max_results" => &["limit"],
        "names" | "tool" | "tools" => &["names"],
        "run_id" => &["id"],
        "id" => &["handle"],
        "element" | "element_id" => &["id"],
        "workdir" | "working_directory" => &["cwd"],
        "replace_all" | "replaceAll" => &["all"],
        "multiSelect" => &["multi_select"],
        "contents" | "file_text" => &["text", "content"],
        "text" => &["content"],
        "url" | "link" => &["url"],
        "goal" => &["task"],
        "message" => &["text", "message"],
        "root" => &["dir", "cwd"],
        "glob" | "include" | "ext" => &["files"],
        "pattern" => &["text"],
        "query" => &["pattern", "text", "question", "symbol", "task"],
        "command" => &["cmd"],
        "cmd" | "shell" | "bash" => &["command"],
        "content" | "body" => &["text"],
        "step" | "title" | "label" | "description" => &["text"],
        "task" => &["goal", "text"],
        "status" | "phase" => &["state"],
        "job" | "job_id" | "jobId" => &["id"],
        "prompt" | "question" | "instruction" | "objective" | "request" => &["goal", "task", "question"],
        "effort" => &["thinking"],
        "purpose" => &["role_purpose"],
        "cwd" => &["worktree"],
        "old_string" | "old_text" | "oldText" | "oldString" | "old_str" => &["old"],
        "new_string" | "new_text" | "newText" | "newString" | "new_str" => &["new"],
        "max_lines" => &["limit"],
        _ => &[],
    }
}

/// The action of the `screen` tool that a model means by the name another browser tool uses. Only names with one
/// meaning: a look, or a page to open.
pub(crate) fn screen_synonym(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "screenshot" | "take_screenshot" | "capture" | "look" => Some("snapshot"),
        "navigate" | "goto" | "go_to" | "visit" => Some("open"),
        "press" | "press_key" => Some("key"),
        _ => None,
    }
}

/// Typestate-Eurykleia (Paper 106): deterministic, lossless, zero-roundtrip argument repair.
/// Repairs only 100% unambiguous cases:
/// - Exact scalar coercion (`"42"` -> `42`, `42.0` -> `42`, `"3.14"` -> `3.14`, `"true"` -> `true`)
/// - Double-encoded JSON array/object string coercion (`"[...]"` -> `[...]`, `"{...}"` -> `{...}`)
/// - Unique case-insensitive enum match (`"HIGH"` -> `"high"`)
/// - Unique known alias or Levenshtein-1 key rename when target key is missing
/// Returns `Some((repaired, log))` iff at least one repair was applied.
pub fn repair_args(schema: &Value, args: &Value) -> Option<(Value, Vec<String>)> {
    let mut out = args.clone();
    let mut log = Vec::new();
    screen_words(schema, &mut out, &mut log);
    default_look(schema, &mut out, &mut log);
    wrap_single_entry(schema, &mut out, &mut log);
    repair_walk(schema, &mut out, "", &mut log);
    if log.is_empty() { None } else { Some((out, log)) }
}

fn is_screen(schema: &Value) -> bool {
    schema["properties"]["action"]["enum"].as_array().is_some_and(|l| l.contains(&json!("zoom_dirty")))
}

/// The names other browser tools give the element, the typed text and the scroll direction.
fn screen_words(schema: &Value, args: &mut Value, log: &mut Vec<String>) {
    let Some(obj) = args.as_object_mut().filter(|_| is_screen(schema)) else { return };
    let action = obj.get("action").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    for key in ["element", "element_id", "id"] {
        if let Some(n) = obj.get(key).and_then(Value::as_u64) {
            obj.insert(key.to_string(), json!(n.to_string()));
            log.push(format!("{}: integer->string ({})", key, n));
        }
    }
    let target = match action.as_str() {
        "type" | "insert_text" => Some("text"),
        "select" => Some("option"),
        _ => None,
    };
    if let Some(target) = target.filter(|t| !obj.contains_key(*t)) {
        if let Some(v) = obj.remove("value") {
            obj.insert(target.to_string(), v);
            log.push(format!("{}: key 'value'->'{}'", target, target));
        }
    }
    let direction = obj.get("direction").and_then(Value::as_str).map(str::to_ascii_lowercase);
    if action == "scroll" {
        if let Some(up) = direction.as_deref().and_then(|d| match d { "up" => Some(true), "down" => Some(false), _ => None }) {
            obj.remove("direction");
            if let Some(n) = obj.get("amount").and_then(Value::as_i64).map(i64::saturating_abs).or(up.then_some(300)) {
                obj.insert("amount".to_string(), json!(if up { -n } else { n }));
            }
            log.push("direction: ->amount".to_string());
        }
    }
}

/// A line number, also as text.
fn line_number(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// A range of lines the way other harnesses give it (`start_line`/`end_line`, `view_range: [2,3]`) becomes `offset` and
/// `limit`, or `lines`, so exactly that range is read. An end of -1 means the end of the file.
fn line_range(props: &serde_json::Map<String, Value>, obj: &mut serde_json::Map<String, Value>, log: &mut Vec<String>) {
    let by_offset = props.contains_key("limit") && props.get("offset").and_then(|o| o["description"].as_str()).is_some_and(|d| d.contains("line"));
    let by_lines = !by_offset && props.get("lines").is_some_and(|l| l["type"] == "array");
    if !by_offset && !by_lines { return; }
    const FIRST: [&str; 5] = ["start_line", "line_start", "startLine", "start", "from"];
    const LAST: [&str; 5] = ["end_line", "line_end", "endLine", "end", "to"];
    const PAIR: [&str; 4] = ["view_range", "line_range", "range", "lines"];
    let unknown = |k: &&str| !props.contains_key(*k) && obj.contains_key(*k);
    let pair_key = PAIR.iter().copied().find(unknown);
    let first_key = FIRST.iter().copied().find(unknown);
    let last_key = LAST.iter().copied().find(unknown);
    let (first, last) = match pair_key {
        Some(k) => {
            let list = obj[k].as_array().cloned().or_else(|| obj[k].as_str().and_then(|s| serde_json::from_str::<Vec<Value>>(s.trim()).ok()));
            let Some([a, b]) = list.as_deref() else { return };
            let (Some(a), Some(b)) = (line_number(a), line_number(b)) else { return };
            (a, b)
        }
        None => {
            let Some(last) = last_key.and_then(|k| line_number(&obj[k])) else { return };
            let first = match first_key { Some(k) => line_number(&obj[k]), None => Some(obj.get("offset").and_then(line_number).unwrap_or(1)) };
            let Some(first) = first else { return };
            (first, last)
        }
    };
    let first = first.max(1);
    if (last != -1 && last < first) || (by_lines && (last == -1 || obj.contains_key("lines"))) { return; }
    for k in [pair_key, first_key, last_key].into_iter().flatten() { obj.remove(k); }
    if by_lines {
        obj.insert("lines".to_string(), json!([first, last]));
    } else {
        obj.insert("offset".to_string(), json!(first));
        if last != -1 { obj.entry("limit").or_insert(json!(last - first + 1)); }
    }
    log.push(format!("line range {}..{}", first, last));
}

/// `screen` without an action means a look: the page of a given url, the desktop when a part of it is named, else what is
/// open. A call that names an element, a text or a key is meant to act; which act is not guessed.
fn default_look(schema: &Value, args: &mut Value, log: &mut Vec<String>) {
    let Some(obj) = args.as_object_mut().filter(|o| is_screen(schema) && o.get("action").is_none_or(|a| a.is_null() || a == "")) else { return };
    const LOOKS: [&str; 9] = ["action", "target", "focus", "find", "level", "scope", "monitor", "url", "task"];
    if !obj.keys().all(|k| LOOKS.contains(&k.as_str())) { return; }
    let given = |k: &str| obj.get(k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    let action = if given("url") { "open" } else if given("scope") || given("monitor") { "desktop" } else { "snapshot" };
    log.push(format!("action: default '{}'", action));
    obj.insert("action".to_string(), json!(action));
}

/// Strips optional markdown ```json ... ``` fences around a JSON string.
fn strip_json_fence(s: &str) -> &str {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let after_lang = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or(rest);
        let body = after_lang.trim_end();
        let body = body.strip_suffix("```").unwrap_or(body);
        body.trim()
    } else {
        t
    }
}

/// Single-pass sanitizer for malformed JSON strings produced by LLMs on array/object fields:
/// escapes literal `\n`, `\r`, `\t` inside JSON string literals and drops trailing commas before `]` or `}`.
fn sanitize_json_once(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 16);
    let mut in_str = false;
    let mut escaped = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            if escaped {
                out.push(c);
                escaped = false;
            } else if c == '\\' {
                out.push(c);
                escaped = true;
            } else if c == '"' {
                out.push(c);
                in_str = false;
            } else if c == '\n' {
                out.push_str("\\n");
            } else if c == '\r' {
                out.push_str("\\r");
            } else if c == '\t' {
                out.push_str("\\t");
            } else if (c as u32) < 0x20 {
                out.push_str(&format!("\\u{:04x}", c as u32));
            } else {
                out.push(c);
            }
        } else if c == '"' {
            out.push(c);
            in_str = true;
        } else if c == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && matches!(chars[j], ']' | '}') {
                // Drop trailing comma before closing bracket/brace.
            } else {
                out.push(c);
            }
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// Tolerantly parses a JSON-encoded array or object string (strictly single-pass, ONLY used on array/object schema fields).
fn parse_tolerant_json(raw: &str, expect_array: bool) -> Option<Value> {
    let open = if expect_array { '[' } else { '{' };
    let try_parse = |candidate: &str| -> Option<Value> {
        let trimmed = strip_json_fence(candidate);
        if !trimmed.starts_with(open) {
            return None;
        }
        let parsed = serde_json::from_str::<Value>(trimmed)
            .or_else(|_| serde_json::from_str::<Value>(&sanitize_json_once(trimmed)))
            .ok()?;
        match (&parsed, expect_array) {
            (Value::Array(_), true) | (Value::Object(_), false) => Some(parsed),
            _ => None,
        }
    };
    let stripped = strip_json_fence(raw);
    if let Some(v) = try_parse(stripped) {
        return Some(v);
    }
    // Single-pass unwrap of double-stringified JSON such as `"\"[...]\""`.
    if stripped.starts_with('"') {
        if let Ok(Value::String(inner)) = serde_json::from_str::<Value>(stripped) {
            return try_parse(&inner);
        }
    }
    None
}

/// One entry given without its list: `{"prompt": "..."}` for a tool that wants `{"tasks": [{"goal": "..."}]}`. The keys
/// that the tool itself does not know become the first entry of the only required list. An agent without a name gets one.
fn wrap_single_entry(schema: &Value, args: &mut Value, log: &mut Vec<String>) {
    let (Some(props), Some(obj)) = (schema["properties"].as_object(), args.as_object_mut()) else { return };
    let required = schema["required"].as_array().map(|r| r.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_else(|| if props.len() == 1 { props.keys().map(String::as_str).collect() } else { Vec::new() });          // `ask_user` has one list and nothing else
    let missing: Vec<&str> = required.into_iter().filter(|r| !obj.contains_key(*r)).collect();
    let [list] = missing[..] else { return };
    let item = &props[list]["items"];
    let (Some("array"), Some(fields)) = (props[list]["type"].as_str(), item["properties"].as_object()) else { return };
    let stray: Vec<String> = obj.keys().filter(|k| !props.contains_key(*k)).cloned().collect();
    let known = |k: &String| fields.contains_key(k) || known_aliases(k).iter().any(|t| fields.contains_key(*t));
    if stray.is_empty() || !stray.iter().all(known) { return; }
    let mut entry: serde_json::Map<String, Value> = stray.iter().filter_map(|k| obj.remove(k).map(|v| (k.clone(), v))).collect();
    name_agent(item, &mut entry);
    log.push(format!("{}: one entry without its list ({})", list, stray.join(", ")));
    obj.insert(list.to_string(), json!([entry]));
}

/// An agent without a name gets one.
fn name_agent(item: &Value, entry: &mut serde_json::Map<String, Value>) {
    if item["required"].as_array().is_some_and(|r| r.contains(&json!("name")) && r.contains(&json!("goal"))) && !entry.contains_key("name") {
        let text = serde_json::to_string(entry).unwrap_or_default();
        entry.insert("name".to_string(), json!(format!("agent-{}", &crate::brief::sha256_hex(text.as_bytes())[..4])));
    }
}

/// A list of entries that arrived as text which is no JSON array: one object, objects without the brackets, a missing
/// closing bracket, or, for a top level list whose entry needs one text, that plain text.
fn loose_list(item: &Value, raw: &str, top: bool) -> Option<Vec<Value>> {
    let fields = item["properties"].as_object()?;
    let text = strip_json_fence(raw);
    if text.starts_with('{') {
        return [format!("[{}]", text), format!("[{}", text)].iter().find_map(|c| parse_tolerant_json(c, true)).and_then(|v| v.as_array().cloned());
    }
    if text.starts_with('[') {
        return [format!("{}]", text), format!("{}}}]", text)].iter().find_map(|c| parse_tolerant_json(c, true)).and_then(|v| v.as_array().cloned());
    }
    let needed: Vec<&str> = item["required"].as_array()?.iter().filter_map(Value::as_str).filter(|k| *k != "name").collect();
    let [field] = needed[..] else { return None };
    if !top || text.is_empty() || fields.get(field)?["type"] != "string" { return None; }
    let mut entry = serde_json::Map::new();
    entry.insert(field.to_string(), json!(text));
    name_agent(item, &mut entry);
    Some(vec![Value::Object(entry)])
}

fn repair_walk(schema: &Value, value: &mut Value, path: &str, log: &mut Vec<String>) {
    let kind = schema["type"].as_str().unwrap_or("");
    match kind {
        "array" => {
            if let Some(s) = value.as_str() {
                let parsed = parse_tolerant_json(s, true).and_then(|v| v.as_array().cloned())
                    .or_else(|| loose_list(&schema["items"], s, !path.contains(['.', '['])));
                if let Some(items) = parsed {
                    log.push(format!("{}: string->array ({} items)", path, items.len()));
                    *value = Value::Array(items);
                }
            }
        }
        "object" => {
            if let Some(s) = value.as_str() {
                if let Some(Value::Object(map)) = parse_tolerant_json(s, false) {
                    log.push(format!("{}: string->object ({} keys)", path, map.len()));
                    *value = Value::Object(map);
                } else if !path.is_empty() && !s.trim().is_empty() {
                    // The plain text of an entry that needs one text and nothing else: `options: ["Yes", "No"]`. A state
                    // that starts as pending is filled in below, so `items: ["a", "b"]` of `plan` is such an entry too.
                    let needed: Vec<&str> = schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str)
                        .filter(|k| !(*k == "state" && schema["properties"]["state"]["enum"].as_array().is_some_and(|e| e.contains(&json!("pending")))))
                        .collect();
                    if let [key] = needed[..] {
                        if schema["properties"][key]["type"] == "string" {
                            log.push(format!("{}: string->object ({})", path, key));
                            *value = json!({key: s});
                        }
                    }
                }
            }
        }
        "integer" => {
            if let Some(s) = value.as_str() {
                if let Ok(n) = s.trim().parse::<i64>() {
                    *value = json!(n);
                    log.push(format!("{}: string->integer ({})", path, n));
                }
            } else if let Some(f) = value.as_f64().filter(|_| value.as_i64().is_none() && value.as_u64().is_none()) {
                if f.is_finite() && f.fract() == 0.0 && f >= (i64::MIN as f64) && f <= (i64::MAX as f64) {
                    let n = f as i64;
                    *value = json!(n);
                    log.push(format!("{}: float->integer ({})", path, n));
                }
            }
        }
        "number" => {
            if let Some(s) = value.as_str() {
                if let Some(f) = s.trim().parse::<f64>().ok().filter(|f| f.is_finite()) {
                    *value = json!(f);
                    log.push(format!("{}: string->number ({})", path, f));
                }
            }
        }
        "boolean" => {
            if let Some(s) = value.as_str() {
                match s.trim().to_ascii_lowercase().as_str() {
                    "true" => {
                        *value = json!(true);
                        log.push(format!("{}: string->boolean (true)", path));
                    }
                    "false" => {
                        *value = json!(false);
                        log.push(format!("{}: string->boolean (false)", path));
                    }
                    _ => {}
                }
            }
        }
        "string" => {
            if let Some(map) = value.as_object() {
                let primary_keys = ["task", "prompt", "question", "query", "text", "description"];
                let meta_keys = ["id", "name", "title", "label"];
                let mut found: Vec<(String, String)> = Vec::new();
                let mut only_primary_and_meta = true;
                for (k, v) in map {
                    if primary_keys.contains(&k.as_str()) {
                        if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            found.push((k.clone(), s.to_string()));
                        } else {
                            only_primary_and_meta = false;
                            break;
                        }
                    } else if !meta_keys.contains(&k.as_str()) {
                        only_primary_and_meta = false;
                        break;
                    }
                }
                if only_primary_and_meta && found.len() == 1 {
                    let (src_key, s) = found.remove(0);
                    *value = Value::String(s);
                    log.push(format!("{}: object({})->string", path, src_key));
                }
            }
        }
        _ => {}
    }

    if let (Some(list), Some(s)) = (schema["enum"].as_array(), value.as_str()) {
        if !list.iter().any(|v| v.as_str() == Some(s)) {
            let matches: Vec<&str> = list
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|cand| cand.eq_ignore_ascii_case(s))
                .collect();
            if matches.len() == 1 {
                let fixed = matches[0].to_string();
                log.push(format!("{}: enum '{}'->'{}'", path, s, fixed));
                *value = json!(fixed);
            } else if list.iter().any(|v| v.as_str() == Some("pending"))
                && list.iter().any(|v| v.as_str() == Some("doing"))
                && list.iter().any(|v| v.as_str() == Some("done"))
            {
                let norm = s.trim().to_ascii_lowercase();
                let mapped = match norm.as_str() {
                    "in_progress" | "in-progress" | "active" | "running" | "wip" | "started" => Some("doing"),
                    "completed" | "complete" | "finished" | "closed" => Some("done"),
                    "todo" | "open" | "queued" | "waiting" | "not_started" => Some("pending"),
                    _ => None,
                };
                if let Some(fixed) = mapped {
                    log.push(format!("{}: enum-synonym '{}'->'{}'", path, s, fixed));
                    *value = json!(fixed);
                }
            } else if let Some(fixed) = screen_synonym(s).filter(|f| list.iter().any(|v| v.as_str() == Some(*f)) && list.iter().any(|v| v.as_str() == Some("zoom_dirty"))) {
                log.push(format!("{}: enum-synonym '{}'->'{}'", path, s, fixed));
                *value = json!(fixed);
            }
        }
    }

    match value {
        Value::Object(obj) => {
            if let Some(props) = schema["properties"].as_object() {
                let open = matches!(schema["additionalProperties"], Value::Bool(true) | Value::Object(_));
                if !open {
                    // A line range the way `read` takes it, for a tool that wants `lines: [first, last]`.
                    if props.contains_key("lines") && !props.contains_key("limit") && !props.contains_key("offset") && !obj.contains_key("lines") {
                        let from = obj.get("offset").map_or(Some(1), Value::as_u64).map(|n| n.max(1));
                        if let (Some(from), Some(count)) = (from, obj.get("limit").and_then(Value::as_u64).filter(|n| (1..=1_000_000).contains(n))) {
                            obj.remove("offset");
                            obj.remove("limit");
                            obj.insert("lines".to_string(), json!([from, from.saturating_add(count - 1)]));
                            log.push(format!("{}: offset/limit->lines", join(path, "lines")));
                        }
                    }
                    line_range(props, obj, log);
                    let unknown: Vec<String> = obj.keys().filter(|k| !props.contains_key(*k)).cloned().collect();
                    for bad in unknown {
                        // Beside a call, `description` is a note about it and never its content.
                        if bad == "description" && path.is_empty() { continue; }
                        let candidate = known_aliases(&bad)
                            .iter()
                            .copied()
                            .find(|t| props.contains_key(*t) && !obj.contains_key(*t))
                            .map(str::to_string)
                            .or_else(|| {
                                if bad.len() < 3 {
                                    return None;
                                }
                                let close: Vec<&String> = props
                                    .keys()
                                    .filter(|k| k.len() >= 3 && !obj.contains_key(*k) && levenshtein(&bad, k) == 1)
                                    .collect();
                                if close.len() == 1 { Some(close[0].clone()) } else { None }
                            });
                        if let Some(target) = candidate {
                            if let Some(v) = obj.remove(&bad) {
                                obj.insert(target.clone(), v);
                                log.push(format!("{}: key '{}'->'{}'", join(path, &target), bad, target));
                            }
                        }
                    }
                }
                let requires_state = schema["required"]
                    .as_array()
                    .map(|arr| arr.iter().any(|v| v.as_str() == Some("state")))
                    .unwrap_or(false);
                if requires_state
                    && !obj.contains_key("state")
                    && props
                        .get("state")
                        .and_then(|s| s["enum"].as_array())
                        .is_some_and(|e| e.iter().any(|v| v.as_str() == Some("pending")))
                    && obj.get("text").and_then(|v| v.as_str()).is_some_and(|s| !s.trim().is_empty())
                {
                    obj.insert("state".to_string(), json!("pending"));
                    log.push(format!("{}: default state='pending'", join(path, "state")));
                }
                for (key, sub) in props {
                    if let Some(v) = obj.get_mut(key) {
                        if !v.is_null() {
                            repair_walk(sub, v, &join(path, key), log);
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(sub) = schema.get("items").filter(|s| s.is_object()) {
                for (i, item) in items.iter_mut().enumerate() {
                    repair_walk(sub, item, &format!("{}[{}]", path, i), log);
                }
            }
        }
        _ => {}
    }
}

/// `repair_args`, then `drop_noise`: the arguments as the call runs, and what changed.
pub fn fix_args(schema: &Value, name: &str, args: &Value) -> (Value, Vec<String>) {
    let (args, log) = repair_args(schema, args).unwrap_or_else(|| (args.clone(), Vec::new()));
    drop_noise(schema, name, args, log)
}

/// Walks `schema` down to the object schema enclosing `arg_path` (e.g. `items[0].foo` -> `properties.items.items`).
fn enclosing_schema<'a>(schema: &'a Value, arg_path: &str) -> &'a Value {
    let Some((parent, _leaf)) = arg_path.rsplit_once('.') else {
        return schema;
    };
    let mut cur = schema;
    for seg in parent.split('.') {
        let base = seg.split('[').next().unwrap_or(seg);
        if let Some(prop) = cur["properties"].get(base) {
            cur = prop;
            if seg.contains('[') {
                if let Some(items) = cur.get("items").filter(|i| i.is_object()) {
                    cur = items;
                }
            }
        } else {
            return schema;
        }
    }
    cur
}

/// Appends a compact 1-line hint of valid keys on `E_EXTRA` or required keys on `E_REQ`.
fn enrich_fail(schema: &Value, f: &Fail) -> String {
    let sub = enclosing_schema(schema, &f.arg);
    match f.code {
        "E_EXTRA" => {
            if let Some(props) = sub["properties"].as_object() {
                let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
                keys.sort_unstable();
                if !keys.is_empty() {
                    return format!("{} Valid keys: {}.", f.text, keys.join(", "));
                }
            }
            f.text.clone()
        }
        "E_REQ" => {
            if let Some(req) = sub["required"].as_array() {
                let keys: Vec<&str> = req.iter().filter_map(|v| v.as_str()).collect();
                if !keys.is_empty() {
                    return format!("{} Required: {}.", f.text, keys.join(", "));
                }
            }
            f.text.clone()
        }
        "E_TYPE" => {
            let item = &sub["properties"][f.arg.rsplit('.').next().unwrap_or(&f.arg)]["items"];
            match item["required"].as_array() {
                Some(req) => {
                    let fields: Vec<String> = req.iter().filter_map(Value::as_str).map(|k| format!("\"{}\": ...", k)).collect();
                    format!("{} Send a JSON array such as [{{{}}}].", f.text, fields.join(", "))
                }
                None => f.text.clone(),
            }
        }
        _ => f.text.clone(),
    }
}

/// The arguments as the call runs, None when they run as they are: for a check that comes before the dispatch.
pub fn repaired(ctx: &Ctx, name: &str, args: &Value) -> Option<Value> {
    if !enabled(ctx) || check(ctx, name, args).is_ok() { return None; }
    let (fixed, log) = fix_args(&schema_of(ctx, name)?, name, args);
    (!log.is_empty()).then_some(fixed)
}

/// Gate + deterministic zero-roundtrip repair + optional linear typestate check.
/// Returns `Ok((Some(repaired), log))` when arguments were losslessly repaired, `Ok((None, vec![]))`
/// when arguments passed as-is, or `Err(refusal)` when the call must not run.
pub fn guard_and_repair(ctx: &Ctx, name: &str, args: &Value) -> Result<(Option<Value>, Vec<String>), String> {
    if !enabled(ctx) {
        return Ok((None, Vec::new()));
    }
    let before = STRIKES.with(|s| s.borrow().get(name).copied().unwrap_or(0));
    if before >= MAX_STRIKES {
        record(ctx, Some("E_STRIKES"));
        return Err(strikes_text(name, None));
    }
    let check_state = |a: &Value| -> Result<(), Fail> {
        if typestate_enabled(ctx) {
            PROTOCOL.with(|p| p.borrow().check_precondition(name, a))
        } else {
            Ok(())
        }
    };
    match check(ctx, name, args).and_then(|_| check_state(args)) {
        Ok(()) => {
            record(ctx, None);
            Ok((None, Vec::new()))
        }
        Err(mut f) => {
            let schema = schema_of(ctx, name);
            if f.code != "E_STATE" {
                if let Some(ref schema) = schema {
                    if let Some((repaired, log)) = Some(fix_args(schema, name, args)).filter(|(_, l)| !l.is_empty()) {
                        match check(ctx, name, &repaired).and_then(|_| check_state(&repaired)) {
                            Ok(()) => {
                                record_repaired(ctx);
                                return Ok((Some(repaired), log));
                            }
                            Err(post) => {
                                f = post;
                            }
                        }
                    }
                }
            }
            record(ctx, Some(f.code));
            let now = before + 1;
            STRIKES.with(|s| s.borrow_mut().insert(name.to_string(), now));
            if now >= MAX_STRIKES {
                crate::autoroute::note_strikes(ctx);
                return Err(strikes_text(name, Some(&f)));
            }
            let mut text = match schema.as_ref() {
                Some(s) => enrich_fail(s, &f),
                None => f.text,
            };
            if name == "run" && matches!(f.arg.as_str(), "run_in_background" | "background") {
                text.push_str(" To run it in the background call job_start with the same command.");
            }
            Err(text)
        }
    }
}

/// Removes what cannot change the meaning of a call: `false`, null or "" for an optional argument of another type, and for
/// a tool that only reads also an argument it does not know. A refusal would cost a whole turn for the same call.
fn drop_noise(schema: &Value, name: &str, mut args: Value, mut log: Vec<String>) -> (Value, Vec<String>) {
    let Some(props) = schema["properties"].as_object() else { return (args, log) };
    let required: Vec<&str> = schema["required"].as_array().map(|r| r.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let Some(map) = args.as_object_mut() else { return (args, log) };
    let keys: Vec<String> = map.keys().cloned().collect();
    for k in keys {
        if required.contains(&k.as_str()) { continue; }
        let v = &map[&k];
        let gone = match props.get(&k) {
            None => crate::tools::only_reads(name)
                || matches!(k.as_str(), "description" | "timeout" | "timeout_ms")
                || (matches!(k.as_str(), "run_in_background" | "background") && matches!(v, Value::Null | Value::Bool(false))),
            Some(p) => {
                let kind = p["type"].as_str().unwrap_or("");
                (v == &json!(false) && !kind.is_empty() && kind != "boolean") || (v == &json!("") && !kind.is_empty() && kind != "string")
                    || (v == &json!("") && p["enum"].is_array()) || v.is_null()
                    // A value the description asks to leave out anyway.
                    || (p["description"].as_str().is_some_and(|d| d.starts_with("Leave out")) && p["enum"].as_array().is_some_and(|e| !e.contains(v)))
            }
        };
        if gone { map.remove(&k); log.push(format!("{}: left out", k)); }
    }
    (args, log)
}

fn record_repaired(ctx: &Ctx) {
    if !ctx.root.is_dir() {
        return;
    }
    let path = ctx.root.join("stats.json");
    let mut v: Value = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}));
    let e = &mut v["eurykleia"];
    let n = |x: &Value| x.as_u64().unwrap_or(0);
    e["checks"] = json!(n(&e["checks"]) + 1);
    e["passes"] = json!(n(&e["passes"]) + 1);
    e["repaired"] = json!(n(&e["repaired"]) + 1);
    if let Ok(text) = serde_json::to_string_pretty(&v) {
        let _ = std::fs::write(path, text);
    }
}

/// The gate in front of a tool call. `None` lets the call run. `Some(text)` is the refusal the model reads; the call
/// does not run. Counts the check in `stats.json`.
pub fn guard(ctx: &Ctx, name: &str, args: &Value) -> Option<String> {
    if !enabled(ctx) {
        return None;
    }
    let before = STRIKES.with(|s| s.borrow().get(name).copied().unwrap_or(0));
    if before >= MAX_STRIKES {
        record(ctx, Some("E_STRIKES"));
        return Some(strikes_text(name, None));
    }
    match check(ctx, name, args) {
        Ok(()) => {
            record(ctx, None);
            None
        }
        Err(f) => {
            record(ctx, Some(f.code));
            let now = before + 1;
            STRIKES.with(|s| s.borrow_mut().insert(name.to_string(), now));
            if now >= MAX_STRIKES {
                crate::autoroute::note_strikes(ctx);
                return Some(strikes_text(name, Some(&f)));
            }
            Some(f.text)
        }
    }
}

fn strikes_text(name: &str, last: Option<&Fail>) -> String {
    match last {
        Some(f) => format!("NOT run. E_STRIKES {}: the watcher stops this tool for the turn after {} failed calls (last {} {}).", name, MAX_STRIKES, f.code, f.arg),
        None => format!("NOT run. E_STRIKES {}: the watcher stops this tool for the turn after {} failed calls.", name, MAX_STRIKES),
    }
}

/// Adds one check to `stats.json`: `checks`, `passes`, `fails` and `codes`, a count per code.
fn record(ctx: &Ctx, code: Option<&str>) {
    if !ctx.root.is_dir() {
        return;
    }
    let path = ctx.root.join("stats.json");
    let mut v: Value = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}));
    let e = &mut v["eurykleia"];
    let n = |x: &Value| x.as_u64().unwrap_or(0);
    e["checks"] = json!(n(&e["checks"]) + 1);
    match code {
        None => e["passes"] = json!(n(&e["passes"]) + 1),
        Some(c) => {
            e["fails"] = json!(n(&e["fails"]) + 1);
            e["codes"][c] = json!(n(&e["codes"][c]) + 1);
        }
    }
    if let Ok(text) = serde_json::to_string_pretty(&v) {
        let _ = std::fs::write(path, text);
    }
}

/// The line for `penelope stats`.
pub fn stats_line(ctx: &Ctx) -> String {
    let v: Value = std::fs::read_to_string(ctx.root.join("stats.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let e = &v["eurykleia"];
    let codes = e["codes"].as_object().map(|o| o.iter().map(|(k, n)| format!("{} {}", k, n)).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    format!("eurykleia: {}, {} checks, {} passes, {} fails{}\n", if enabled(ctx) { "on" } else { "off" },
            e["checks"].as_u64().unwrap_or(0), e["passes"].as_u64().unwrap_or(0), e["fails"].as_u64().unwrap_or(0),
            if codes.is_empty() { String::new() } else { format!(" ({})", codes) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-eurykleia-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        crate::config::load(&root)
    }

    fn code(r: Result<(), Fail>) -> String {
        r.err().map(|f| format!("{} {}", f.code, f.arg)).unwrap_or_default()
    }

    #[test]
    fn e_name_unknown_tool() {
        let c = ctx("name");
        let f = check(&c, "reed", &json!({})).unwrap_err();
        assert_eq!(f.text, "NOT run. E_NAME reed: no tool of this name.");
    }

    #[test]
    fn e_req_missing_argument() {
        let c = ctx("req");
        let f = check(&c, "read", &json!({})).unwrap_err();
        assert_eq!(f.text, "NOT run. E_REQ path: required by read.");
        assert!(check(&c, "write", &json!({"path": "pkg/__init__.py", "text": ""})).is_ok(), "an empty file");
        assert!(check(&c, "edit", &json!({"path": "a", "edits": [{"old": "x", "new": ""}]})).is_ok(), "a deleted passage");
        assert_eq!(code(check(&c, "write", &json!({"path": "", "text": "x"}))), "E_REQ path");
        assert_eq!(code(check(&c, "edit", &json!({"path": "a", "edits": [{"old": "x"}]}))), "E_REQ edits[0].new");
    }

    #[test]
    fn e_type_wrong_json_type() {
        let c = ctx("type");
        let f = check(&c, "read", &json!({"path": 7})).unwrap_err();
        assert_eq!(f.text, "NOT run. E_TYPE path: expected string, got integer.");
        assert_eq!(code(check(&c, "read", &json!({"path": "a", "limit": "many"}))), "E_TYPE limit");
        assert_eq!(code(check(&c, "read", &json!(["a"]))), "E_TYPE arguments");
    }

    #[test]
    fn e_extra_argument_outside_the_schema() {
        let c = ctx("extra");
        let f = check(&c, "read", &json!({"path": "a", "colour": "red"})).unwrap_err();
        assert_eq!(f.text, "NOT run. E_EXTRA colour: not an argument of read.");
        assert_eq!(code(check(&c, "plan", &json!({"items": [{"text": "a", "state": "done", "id": 1}]}))), "E_EXTRA items[0].id");
        assert!(check(&c, "plan", &json!({"steps": [{"id": "a", "goal": "Read", "state": "done"}]})).is_ok(), "a plan written late may name what is done");
        // An open object takes any key.
        assert!(check(&c, "http_request", &json!({"url": "https://a.example", "headers": {"X-Any": "1"}})).is_ok());
    }

    #[test]
    fn e_fmt_enum_range_and_described_formats() {
        let c = ctx("fmt");
        assert_eq!(code(check(&c, "memory_note", &json!({"text": "x", "scope": "everywhere"}))), "E_FMT scope");
        let schema = json!({"type": "object", "required": ["day"], "properties": {
            "day": {"type": "string", "description": "Day as YYYY-MM-DD."},
            "at": {"type": "string", "description": "ISO 8601 date-time."},
            "where": {"type": "string", "description": "City, State, for example Austin, TX."},
            "to": {"type": "string", "description": "The email address of the recipient."},
            "link": {"type": "string", "format": "uri"},
            "n": {"type": "integer", "minimum": 1, "maximum": 20}}});
        let ok = json!({"day": "2024-02-29", "at": "2026-03-01T09:30:00Z", "where": "Austin, TX", "to": "a@b.example", "link": "https://b.example/x", "n": 20});
        assert!(check_schema("t", &schema, &ok).is_ok());
        let bad = |k: &str, v: Value| { let mut a = ok.clone(); a[k] = v; code(check_schema("t", &schema, &a)) };
        assert_eq!(bad("day", json!("2023-02-29")), "E_FMT day");
        assert_eq!(bad("day", json!("01.03.2026")), "E_FMT day");
        assert_eq!(bad("at", json!("2026-03-01")), "E_FMT at");
        assert_eq!(bad("at", json!("2026-03-01T25:00:00Z")), "E_FMT at");
        assert_eq!(bad("where", json!("Austin")), "E_FMT where");
        assert_eq!(bad("to", json!("a.b.example")), "E_FMT to");
        assert_eq!(bad("link", json!("b.example/x")), "E_FMT link");
        assert_eq!(bad("n", json!(0)), "E_FMT n");
        assert_eq!(bad("n", json!(21)), "E_FMT n");
        for good in ["2026-03-01T09:30", "2026-03-01T09:30:00.5+02:00", "2026-03-01 09:30:00-0500"] {
            assert!(is_datetime(good), "{}", good);
        }
    }

    #[test]
    fn checks_run_in_the_stated_order() {
        let c = ctx("order");
        // Missing path and a stray argument: E_REQ comes first. A wrong type and a stray argument: E_TYPE first.
        assert_eq!(code(check(&c, "read", &json!({"stray": 1}))), "E_REQ path");
        assert_eq!(code(check(&c, "read", &json!({"path": 1, "stray": 1}))), "E_TYPE path");
        assert_eq!(code(check(&c, "memory_note", &json!({"text": "x", "scope": "no", "stray": 1}))), "E_EXTRA stray");
    }

    #[test]
    fn a_valid_call_passes_and_runs_unchanged() {
        let c = ctx("valid");
        let dir = c.root.join("w");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        let args = json!({"path": "a.txt", "cwd": dir.to_string_lossy()});
        assert!(guard(&c, "read", &args).is_none());
        let on = crate::tools::dispatch_retry(&c, "lead", "read", &args);
        let mut off_ctx = c.clone();
        off_ctx.cfg["eurykleia"] = json!("off");
        let off = crate::tools::dispatch_retry(&off_ctx, "lead", "read", &args);
        assert_eq!(on, off);
        assert!(on.1 && on.0.contains("one"), "{:?}", on);
    }

    #[test]
    fn too_many_failed_calls_close_the_tool_for_the_turn() {
        let c = ctx("strikes");
        begin_turn();
        for _ in 1..MAX_STRIKES {
            assert!(guard(&c, "read", &json!({})).unwrap().starts_with("NOT run. E_REQ path"));
        }
        let third = guard(&c, "read", &json!({})).unwrap();
        assert!(third.starts_with("NOT run. E_STRIKES read:") && third.contains("stops this tool for the turn"), "{}", third);
        // Now even a valid call is stopped, other tools are not, and a new turn opens the tool again.
        assert!(guard(&c, "read", &json!({"path": "a"})).unwrap().starts_with("NOT run. E_STRIKES read"));
        assert!(guard(&c, "tree", &json!({})).is_none());
        begin_turn();
        assert!(guard(&c, "read", &json!({"path": "a"})).is_none());
        let said = crate::tools::dispatch_retry(&c, "lead", "read", &json!({}));
        assert!(!said.1 && said.0.starts_with("NOT run. E_REQ"));
    }

    #[test]
    fn off_disables_the_watcher() {
        let mut c = ctx("off");
        c.cfg["eurykleia"] = json!("off");
        begin_turn();
        for _ in 0..5 {
            assert!(guard(&c, "read", &json!({})).is_none());
        }
        assert!(!enabled(&c));
        assert!(!c.root.join("stats.json").exists());
    }

    #[test]
    fn the_counts_land_in_stats() {
        let c = ctx("stats");
        begin_turn();
        guard(&c, "tree", &json!({}));
        guard(&c, "read", &json!({}));
        guard(&c, "nope", &json!({}));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(c.root.join("stats.json")).unwrap()).unwrap();
        let e = &v["eurykleia"];
        assert_eq!((e["checks"].as_u64(), e["passes"].as_u64(), e["fails"].as_u64()), (Some(3), Some(1), Some(2)));
        assert_eq!(e["codes"]["E_REQ"], 1);
        assert_eq!(e["codes"]["E_NAME"], 1);
        assert!(stats_line(&c).contains("3 checks, 1 passes, 2 fails"));
    }

    #[test]
    fn every_built_in_tool_accepts_its_own_minimal_call() {
        let c = ctx("builtin");
        for t in crate::spec::TOOLS {
            let schema: Value = serde_json::from_str(t.schema).unwrap();
            let mut args = serde_json::Map::new();
            for (k, sub) in schema["properties"].as_object().unwrap() {
                if !schema["required"].as_array().unwrap_or(&vec![]).iter().any(|r| r == k) {
                    continue;
                }
                let v = match sub["type"].as_str().unwrap_or("string") {
                    "integer" => json!(1),
                    "boolean" => json!(true),
                    "array" => json!(["x"]),
                    "object" => json!({"task": "t"}),
                    _ => sub["enum"][0].as_str().map(|s| json!(s)).unwrap_or(json!("https://a.example/x")),
                };
                args.insert(k.clone(), v);
            }
            // Nested required fields need their own values; only the top level is checked here.
            let r = check(&c, t.name, &Value::Object(args));
            if let Err(f) = &r {
                assert!(f.arg.contains('[') || f.arg.contains('.'), "{}: {}", t.name, f.text);
            }
        }
    }

    #[test]
    fn a_look_without_an_action_and_answers_as_plain_texts_run() {
        let screen = crate::spec::schema("screen").unwrap();
        let action = |a: Value| repair_args(&screen, &a).map(|(v, _)| v["action"].as_str().unwrap_or("").to_string()).unwrap_or_default();
        assert_eq!(action(json!({"level": "compact"})), "snapshot");
        assert_eq!(action(json!({"url": "http://localhost:3000"})), "open");
        assert_eq!(action(json!({"find": "Penelope", "scope": "window"})), "desktop");
        assert_eq!(action(json!({"id": "b1"})), "", "a click is never guessed");
        assert_eq!(action(json!({"text": "hello"})), "");
        let ask = crate::spec::schema("ask_user").unwrap();
        let fixed = |a: Value| { let v = repair_args(&ask, &a).map(|(v, _)| v).unwrap_or(a); check_schema("ask_user", &ask, &v).map_err(|f| f.text).unwrap(); v };
        let v = fixed(json!({"questions": "[{\"question\": \"Install now?\", \"options\": [\"Yes\", \"No\"]}]"}));
        assert_eq!(v["questions"][0]["options"], json!([{"label": "Yes"}, {"label": "No"}]));
        assert_eq!(fixed(json!({"question": "Which address?"}))["questions"], json!([{"question": "Which address?"}]));
        assert_eq!(fixed(json!({"questions": ["Which address?"]}))["questions"], json!([{"question": "Which address?"}]));
    }

    #[test]
    fn typestate_eurykleia_repairs_scalars_enums_and_unique_aliases() {
        let schema = json!({
            "type": "object",
            "required": ["path", "limit"],
            "properties": {
                "path": {"type": "string"},
                "limit": {"type": "integer"},
                "dry_run": {"type": "boolean"},
                "mode": {"type": "string", "enum": ["fast", "deep"]}
            }
        });
        let raw = json!({"file_path": "src/main.rs", "limit": "42", "dry_run": "true", "mode": "FAST"});
        let (repaired, log) = repair_args(&schema, &raw).expect("should repair");
        assert_eq!(repaired, json!({"path": "src/main.rs", "limit": 42, "dry_run": true, "mode": "fast"}));
        assert_eq!(log.len(), 4);
        assert!(check_schema("demo", &schema, &repaired).is_ok());

        // Ambiguous Levenshtein-1 key must NOT be guessed.
        let ambig_schema = json!({
            "type": "object",
            "properties": {
                "cat": {"type": "string"},
                "cut": {"type": "string"}
            }
        });
        assert!(repair_args(&ambig_schema, &json!({"cot": "x"})).is_none());
    }

    #[test]
    fn typestate_eurykleia_guard_and_repair_saves_roundtrip_and_enforces_protocol() {
        let mut c = ctx("typestate");
        c.cfg["eurykleia_typestate"] = json!(true);
        begin_turn();

        // Zero-roundtrip repair: `file_path` -> `path` and `"25"` -> `25` on `read` succeeds without strike!
        let (repaired, log) = guard_and_repair(&c, "read", &json!({"file_path": "src/lib.rs", "limit": "25"})).unwrap();
        let fixed = repaired.expect("expected repaired args");
        assert_eq!(fixed["path"], json!("src/lib.rs"));
        assert_eq!(fixed["limit"], json!(25));
        assert!(!log.is_empty());

        // Typestate: editing before `note_success("read", ...)` is refused with E_STATE.
        let edit_args = json!({"path": "src/lib.rs", "edits": [{"old": "a", "new": "b"}]});
        let err = guard_and_repair(&c, "edit", &edit_args).unwrap_err();
        assert!(err.starts_with("NOT run. E_STATE path:"), "{}", err);

        // After recording the read, the edit passes!
        note_success("read", &json!({"path": "./src/lib.rs"}));
        assert!(guard_and_repair(&c, "edit", &edit_args).is_ok());
    }

    #[test]
    fn repairs_double_encoded_arrays_objects_and_reverse_aliases() {
        let ask_schema = json!({
            "type": "object",
            "required": ["questions"],
            "properties": {
                "questions": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["question", "options"],
                        "properties": {
                            "header": {"type": "string"},
                            "question": {"type": "string"},
                            "options": {"type": "array"}
                        }
                    }
                }
            }
        });
        let raw_ask = json!({"questions": "[{\"header\":\"Scope\",\"question\":\"Which?\",\"options\":[\"A\",\"B\"]}]"});
        let (repaired_ask, _) = repair_args(&ask_schema, &raw_ask).expect("should coerce JSON string array");
        assert!(check_schema("ask_user", &ask_schema, &repaired_ask).is_ok());

        let run_schema = json!({
            "type": "object",
            "required": ["command"],
            "properties": {
                "command": {"type": "string"},
                "meta": {"type": "object"}
            }
        });
        let raw_run = json!({"cmd": "ls -la", "meta": "{\"cwd\":\"/tmp\"}"});
        let (repaired_run, _) = repair_args(&run_schema, &raw_run).expect("should alias cmd->command and coerce object");
        assert_eq!(repaired_run["command"], json!("ls -la"));
        assert_eq!(repaired_run["meta"]["cwd"], json!("/tmp"));
        assert!(check_schema("run", &run_schema, &repaired_run).is_ok());
    }

    #[test]
    fn repairs_plan_job_read_scouts_and_scout_common_aliases() {
        let c = ctx("repair-common");
        begin_turn();

        // 1. plan with step/title, missing state, and status: "in_progress"
        let (rep_plan, _) = guard_and_repair(
            &c,
            "plan",
            &json!({"items": [
                {"step": "Baseline check", "status": "in_progress"},
                {"title": "Security audit"}
            ]}),
        )
        .unwrap();
        let fixed_plan = rep_plan.expect("plan should be repaired");
        assert_eq!(
            fixed_plan,
            json!({"items": [
                {"text": "Baseline check", "state": "doing"},
                {"text": "Security audit", "state": "pending"}
            ]})
        );

        // 2. job_read with {"job": "7"} -> {"id": 7}
        let (rep_job, _) = guard_and_repair(&c, "job_read", &json!({"job": "7"})).unwrap();
        assert_eq!(rep_job.expect("job_read should be repaired"), json!({"id": 7}));

        // attachment_read with the line range of `read`
        let (rep_att, _) = guard_and_repair(&c, "attachment_read", &json!({"uri": "penelope-local://ab", "offset": 121, "limit": 120})).unwrap();
        assert_eq!(rep_att.expect("attachment_read should be repaired"), json!({"uri": "penelope-local://ab", "lines": [121, 240]}));

        // 3. scouts with object items [{"prompt": "..."}, {"task": "...", "name": "s2"}]
        let (rep_scouts, _) = guard_and_repair(
            &c,
            "scouts",
            &json!({"tasks": [
                {"prompt": "Read README"},
                {"task": "Check Cargo", "name": "s2"}
            ]}),
        )
        .unwrap();
        assert_eq!(
            rep_scouts.expect("scouts should unwrap task objects"),
            json!({"tasks": ["Read README", "Check Cargo"]})
        );

        // 4. scout with {"prompt": "Find auth.rs"} -> {"task": "Find auth.rs"}
        let (rep_scout, _) = guard_and_repair(&c, "scout", &json!({"prompt": "Find auth.rs"})).unwrap();
        assert_eq!(rep_scout.expect("scout prompt->task should be repaired"), json!({"task": "Find auth.rs"}));
    }

    #[test]
    fn allows_empty_string_deletions_tolerant_json_post_repair_errors_and_url_non_false_positive() {
        let c = ctx("ergo");
        begin_turn();

        // 1. Empty string allowed for `edit.new`, `multi_edit.*.new`, and `write.text`
        assert!(check(&c, "edit", &json!({"path": "a.rs", "old": "dead_code", "new": ""})).is_ok());
        assert!(check(&c, "edit", &json!({"path": "a.rs", "edits": [{"old": "dead", "new": ""}]})).is_ok());
        assert!(check(&c, "multi_edit", &json!({"files": [{"path": "a.rs", "edits": [{"old": "x", "new": ""}]}]})).is_ok());
        assert!(check(&c, "write", &json!({"path": "empty.txt", "text": ""})).is_ok());
        // Other required fields still reject empty strings
        assert_eq!(code(check(&c, "read", &json!({"path": ""}))), "E_REQ path");

        // 2. Tolerant JSON unwrapping on array/object schema fields (fences, trailing commas, control chars, double-stringified)
        let (rep_fenced, _) = guard_and_repair(
            &c,
            "plan",
            &json!({"items": "```json\n[\n  {\"text\": \"Line1\nLine2\", \"state\": \"pending\",},\n]\n```"}),
        )
        .unwrap();
        let fixed = rep_fenced.expect("fenced JSON with trailing comma and newline should unwrap");
        assert_eq!(fixed["items"][0]["text"], json!("Line1\nLine2"));

        let double_encoded = serde_json::to_string("[{\"text\":\"Step A\",\"state\":\"done\"}]").unwrap();
        let (rep_double, _) = guard_and_repair(&c, "plan", &json!({"items": double_encoded})).unwrap();
        assert_eq!(rep_double.expect("double-stringified array should unwrap")["items"][0]["text"], json!("Step A"));

        // Literal code strings in `write.text` must NEVER be mutated
        let code_str = "```json\n[1, 2,]\n```";
        assert!(guard_and_repair(&c, "write", &json!({"path": "a.md", "text": code_str})).unwrap().0.is_none());

        // 3. Post-repair error is returned (not stale pre-repair error) with compact 1-line valid/required key hints
        begin_turn();
        let err = guard_and_repair(&c, "plan", &json!({"items": "[{\"bogus\": \"x\"}]"})).unwrap_err();
        assert!(err.contains("items[0]"), "expected post-repair inner error, got: {}", err);
        assert!(err.contains("Required:") || err.contains("Valid keys:"), "expected hint in error: {}", err);

        begin_turn();
        let extra_err = guard_and_repair(&c, "run", &json!({"command": "ls", "nonsense": 1})).unwrap_err();
        assert!(extra_err.contains("E_EXTRA nonsense") && extra_err.contains("Valid keys:") && extra_err.contains("command"), "{}", extra_err);
        // A tool that only reads runs without the argument it does not know: a refusal would cost a whole turn.
        begin_turn();
        assert_eq!(guard_and_repair(&c, "read", &json!({"path": "a.rs", "nonsense": 1})).unwrap().0, Some(json!({"path": "a.rs"})));

        // 4. URL check does not false-positive on `attachment_read.uri` or "path or url" descriptions
        assert!(check(&c, "attachment_read", &json!({"uri": "att-local-123"})).is_ok());
        let path_or_url_schema = json!({
            "type": "object",
            "required": ["src"],
            "properties": {"src": {"type": "string", "description": "Local file path or URL to inspect."}}
        });
        assert!(check_schema("inspect", &path_or_url_schema, &json!({"src": "/tmp/file.png"})).is_ok());

        // 5. Agent aliases: prompt->goal, effort->thinking, purpose->role_purpose, cwd->worktree
        begin_turn();
        let (rep_agent, _) = guard_and_repair(&c, "agent", &json!({"name": "w1", "prompt": "fix it", "effort": "low", "purpose": "backend"})).unwrap();
        let fa = rep_agent.expect("agent aliases should repair");
        assert_eq!(fa["goal"], json!("fix it"));
        let (rep_spawn, _) = guard_and_repair(&c, "agents_spawn", &json!({"tasks": [{"name": "w1", "task": "do it", "cwd": "sub"}]})).unwrap();
        let fs = rep_spawn.expect("agents_spawn aliases should repair");
        assert_eq!(fs["tasks"][0]["goal"], json!("do it"));
        assert_eq!(fs["tasks"][0]["worktree"], json!("sub"));

        // 6. One entry without its list: a run of 26.12. lost a round with it.
        let (one, _) = guard_and_repair(&c, "agents_spawn", &json!({"prompt": "Check package B", "cwd": "sub"})).unwrap();
        let one = one.expect("a single task becomes the list");
        assert_eq!((&one["tasks"][0]["goal"], &one["tasks"][0]["worktree"]), (&json!("Check package B"), &json!("sub")));
        assert!(one["tasks"][0]["name"].as_str().is_some_and(|n| n.starts_with("agent-") && n.len() == 10), "{}", one);
        let (one, _) = guard_and_repair(&c, "multi_edit", &json!({"cwd": "sub", "path": "a.js", "edits": [{"old": "a", "new": "b"}]})).unwrap();
        assert_eq!(one.unwrap(), json!({"cwd": "sub", "files": [{"path": "a.js", "edits": [{"old": "a", "new": "b"}]}]}));
        begin_turn();
        assert!(guard_and_repair(&c, "agents_spawn", &json!({"prompt": "x", "colour": 1})).is_err(), "an unknown key stays an error");
    }

    /// The arguments as the call runs, or the refusal.
    fn ran(c: &Ctx, name: &str, args: Value) -> Result<Value, String> {
        begin_turn();
        guard_and_repair(c, name, &args).map(|(r, _)| r.unwrap_or(args))
    }

    #[test]
    fn the_names_of_other_harnesses_run_at_once() {
        let c = ctx("aliases");
        for (name, given, want) in [
            ("edit", json!({"path": "a", "oldText": "x", "newText": "y", "replace_all": true}), json!({"path": "a", "old": "x", "new": "y", "all": true})),
            ("multi_edit", json!({"files": [{"path": "a", "edits": [{"old_str": "x", "new_str": "y", "replace_all": true}]}]}), json!({"files": [{"path": "a", "edits": [{"old": "x", "new": "y", "all": true}]}]})),
            ("write", json!({"path": "a", "contents": "x", "description": "notes"}), json!({"path": "a", "text": "x"})),
            ("run", json!({"command": "ls", "description": "list", "timeout": 120000, "run_in_background": false, "workdir": "src"}), json!({"command": "ls", "cwd": "src", "description": "list"})),
            ("ask_user", json!({"questions": [{"question": "Q?", "multiSelect": true}]}), json!({"questions": [{"question": "Q?", "multi_select": true}]})),
            ("plan", json!({"items": ["a", "b"]}), json!({"items": [{"text": "a", "state": "pending"}, {"text": "b", "state": "pending"}]})),
            ("screen", json!({"action": "click", "element": 3}), json!({"action": "click", "id": "3"})),
            ("screen", json!({"action": "type", "id": "3", "value": "x"}), json!({"action": "type", "id": "3", "text": "x"})),
            ("screen", json!({"action": "scroll", "direction": "Up"}), json!({"action": "scroll", "amount": -300})),
            ("screen", json!({"action": "snapshot", "level": "medium"}), json!({"action": "snapshot"})),
            ("scout", json!({"question": "count"}), json!({"task": "count"})),
            ("telemach_code", json!({"path": "a.py", "func_name": "f", "signature": "def f():", "description": "d"}), json!({"file_path": "a.py", "func_name": "f", "signature": "def f():", "description": "d"})),
            ("handle_show", json!({"id": "$h1:ab"}), json!({"handle": "$h1:ab"})),
            ("attachment_read", json!({"uri": "u", "end": 40}), json!({"uri": "u", "lines": [1, 40]})),
        ] {
            assert_eq!(ran(&c, name, given), Ok(want), "{}", name);
        }
        let said = ran(&c, "run", json!({"command": "ls", "run_in_background": true})).unwrap_err();
        assert!(said.contains("job_start"), "{}", said);
        let said = ran(&c, "write", json!({"path": "a", "description": "only a note"})).unwrap_err();
        assert!(said.contains("E_REQ"), "a note is not the content: {}", said);
    }

    #[test]
    fn a_line_range_reads_exactly_that_range() {
        let c = ctx("range");
        for given in [json!({"start_line": 2, "end_line": 3}), json!({"lines": [2, 3]}), json!({"line_start": "2", "line_end": "3"}), json!({"view_range": [2, 3]}), json!({"offset": 2, "end_line": 3})] {
            let mut given = given;
            given["path"] = json!("a");
            assert_eq!(ran(&c, "read", given.clone()), Ok(json!({"path": "a", "offset": 2, "limit": 2})), "{}", given);
        }
        assert_eq!(ran(&c, "read", json!({"path": "a", "view_range": [5, -1]})), Ok(json!({"path": "a", "offset": 5})));
    }

    #[test]
    fn a_task_list_as_text_becomes_tasks_or_the_refusal_names_the_form() {
        let c = ctx("tasks");
        let goal = |a: Value| ran(&c, "agents_spawn", a).unwrap()["tasks"][0]["goal"].clone();
        assert_eq!(goal(json!({"tasks": "look around"})), json!("look around"));
        assert_eq!(goal(json!({"tasks": "{\"name\": \"a\", \"goal\": \"g\"}"})), json!("g"));
        assert_eq!(goal(json!({"tasks": "[{\"name\": \"a\", \"goal\": \"g\"}"})), json!("g"));
        let said = ran(&c, "agents_spawn", json!({"tasks": "[{name: a}]"})).unwrap_err();
        assert!(said.contains("Send a JSON array such as [{\"name\": ..., \"goal\": ...}]."), "{}", said);
    }
}
