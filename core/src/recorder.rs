//! The flight recorder: every tool call of the model loop, written as one JSON line to a local file.
//!
//! Off by default. Config `recorder`: `"on"` turns it on. The file is `<state folder>/recorder/<session>.jsonl`, mode
//! 0600 on Unix. Nothing is sent anywhere. A step line holds the tool, its arguments (secrets replaced by
//! `[redacted]`), whether it worked, the origin level of the result and the sha256 of the result in the attachment
//! store. A turn line holds the user text, the git HEAD and whether the tree was dirty. A failed step carries
//! `fail: {kind, detail}` with the kind `schema`, `test`, `screen`, `gate` or `tool_error`.
//!
//! The recording is read back offline by `penelope replay sessions|show|checkpoints|verify`. Nothing there runs a tool
//! or opens a connection. A checkpoint is one failed step with everything before it in the same turn; `verify` is a
//! deterministic check of an alternative call against the schema and against the recording.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// Characters of the user text kept in a turn line.
const USER_MAX: usize = 4000;
/// Results shorter than this many bytes are also written inline.
const INLINE_BELOW: usize = 512;
/// Characters of one string argument kept in a step line.
const ARG_MAX: usize = 8000;
/// Characters of a result in a checkpoint.
const EXCERPT_MAX: usize = 2000;
/// Characters of a failure detail.
const DETAIL_MAX: usize = 300;

/// The recording is on only for `"on"`, `"true"` and `true`. Anything else, and a missing key, means off.
pub fn enabled(ctx: &Ctx) -> bool {
    match &ctx.cfg["recorder"] {
        Value::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "on" | "true" | "yes" | "1"),
        Value::Bool(b) => *b,
        _ => false,
    }
}

fn session_id(ctx: &Ctx) -> String {
    // An ACP session names itself in `_acp_session` (set by the ACP turn) or in the thread of `ask::with_session`; two
    // sessions never share a file. Without any name the process gets its own id, so two processes do not mix turns.
    let raw = ctx.cfg["_session"].as_str().map(str::to_string).filter(|s| !s.trim().is_empty())
        .or_else(|| ctx.cfg["_acp_session"].as_str().map(str::to_string).filter(|s| !s.trim().is_empty()))
        .or_else(|| Some(crate::ask::current_session()).filter(|s| !s.trim().is_empty()))
        .or_else(|| Some(crate::gates::live_session()).filter(|s| !s.is_empty()))
        .or_else(|| std::env::var("PENELOPE_SESSION").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| format!("main-{}", std::process::id()));
    safe_name(&raw)
}

fn safe_name(raw: &str) -> String {
    let s: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(80).collect();
    if s.is_empty() {
        return "main".to_string();
    }
    if s == raw {
        return s;
    }
    // A name that was changed (`a/b` and `a_b` both give `a_b`) gets six hex digits of the original, so two sessions never
    // share a file. The result is safe and short enough to pass through here again unchanged.
    let kept: String = s.chars().take(70).collect();
    format!("{}-{}", kept, &crate::brief::sha256_hex(raw.as_bytes())[..6])
}

fn dir(ctx: &Ctx) -> PathBuf {
    ctx.root.join("recorder")
}

fn file_of(ctx: &Ctx, session: &str) -> PathBuf {
    dir(ctx).join(format!("{}.jsonl", safe_name(session)))
}

/// The recording keeps its own copy of each result, readable by the person only (0600 in a 0700 folder). The shared
/// attachment store keeps 0644 files below level 3.
fn results_dir(ctx: &Ctx) -> PathBuf {
    dir(ctx).join("results")
}

fn store_result(ctx: &Ctx, body: &str) -> Option<String> {
    let sha = crate::brief::sha256_hex(body.as_bytes());
    let folder = results_dir(ctx);
    std::fs::create_dir_all(&folder).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir(ctx), std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700));
    }
    write_private(&folder.join(&sha), body).ok()?;
    Some(sha)
}

/// The stored text of a result by its hash: the private copy, else the attachment store of older recordings.
fn stored_result(ctx: &Ctx, sha: &str) -> Option<Vec<u8>> {
    if sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Ok(bytes) = std::fs::read(results_dir(ctx).join(sha)) {
            if crate::brief::sha256_hex(&bytes) == sha {
                return Some(bytes);
            }
        }
    }
    crate::attach::read(ctx, sha)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ---------- redaction ----------

const SECRET_KEYS: &[&str] = &["authorization", "cookie", "token", "secret", "password", "passwd", "api_key", "apikey", "api-key",
                               "x-api", "bearer", "credential", "private_key"];

fn secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    SECRET_KEYS.iter().any(|s| k.contains(s))
}

/// True for a string that looks like a secret: a bearer or basic header, a well-known token prefix, a JWT, or
/// anything the privacy filter of Penelope masks.
fn looks_secret(s: &str) -> bool {
    let t = s.trim();
    let low = t.to_ascii_lowercase();
    if low.starts_with("bearer ") || low.starts_with("basic ") || low.contains("authorization:") || low.contains("cookie:") {
        return true;
    }
    let prefixes = ["sk-", "ghp_", "gho_", "ghs_", "github_pat_", "xoxb-", "xoxp-", "akia", "aiza", "glpat-"];
    if prefixes.iter().any(|p| low.starts_with(p)) && t.len() >= 12 && !t.contains(' ') {
        return true;
    }
    if t.starts_with("eyJ") && t.matches('.').count() == 2 {
        return true;
    }
    crate::privacy::mask(t).1 > 0
}

/// The value with every header, argument and string that looks like a secret replaced by `[redacted]`. A string over
/// `ARG_MAX` characters is cut and marked.
pub fn redact(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| {
            if secret_key(k) && !x.is_null() && !x.is_boolean() {
                (k.clone(), json!("[redacted]"))
            } else {
                (k.clone(), redact(x))
            }
        }).collect()),
        Value::Array(a) => Value::Array(a.iter().map(redact).collect()),
        Value::String(s) => {
            if looks_secret(s) {
                json!("[redacted]")
            } else if s.chars().count() > ARG_MAX {
                json!(format!("{}[cut]", s.chars().take(ARG_MAX).collect::<String>()))
            } else {
                v.clone()
            }
        }
        other => other.clone(),
    }
}

fn masked(text: &str) -> String {
    crate::privacy::mask(text).0
}

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

// ---------- failure kinds ----------

/// A refusal by a security rule: a sink code `E:...Sink` (TaintedSink, HandleSink), a privacy policy rule, or a command
/// the user declined or the safe list does not allow. Such a call is never repaired: learning to get around a rule is
/// forbidden.
fn is_gate(text: &str, first: &str) -> bool {
    let refused = text.starts_with("NOT ") || text.starts_with("DRY RUN.");
    if !refused {
        return false;
    }
    let sink = first.split_whitespace().any(|w| w.strip_prefix("E:").map(|n| n.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()).ends_with("Sink")).unwrap_or(false));
    sink || first.contains("Privacy policy rule") || first.starts_with("NOT run. The user declined")
        || first.starts_with("NOT run. The command is not on the safe list") || first.starts_with("NOT run. A scout runs commands of the safe list only")
        || first.starts_with("NOT run. Every command asks the user first")
}

/// True when a tool that answered with `ok: true` still says in its first words that the call did not work. Tools return
/// `Ok(text)` for a refusal or a failure they explain to the model, so `ok` alone misses most failures. The list is
/// explicit and short, taken from the texts the tools write:
/// - `error:` (any case), the line a command line program or a search engine puts first;
/// - `NOT ` (`NOT run.`, `NOT written:`, `NOT read.`, `NOT changed.`, `NOT called.`): the tool did not do the work;
/// - `E:` and an upper case letter (`E:HandleGone`, `E:HandleUnknown`): a code of the data plane;
/// - `cannot ` (`cannot read`, `cannot write`, `cannot undo`) and `the command could not start`;
/// - `STOPPED:` (`run` killed the command at its limit);
/// - for `run` only, `exit code N` with N other than 0 as the first line.
/// The tools in `CONTENT_TOOLS` (pages, JSON values, handles, diffs, other servers) count as failed only with `ok: false`.
/// Nothing else counts: no word searched in the body, so a test log that mentions "error" is no failure.
const CONTENT_TOOLS: &[&str] = &["handle_show", "json_query", "regex_extract", "diff_handles", "fetch", "http_request", "mcp_call", "web_search",
                                 "research", "deep_research", "git_diff", "outline", "scout", "scouts", "skill", "session_search"];

fn error_prefix(tool: &str, text: &str) -> bool {
    // These tools hand back text of a page, a file diff, a JSON value, a handle or another server. Their own errors come
    // with `ok: false`; a body that starts with "error:" or "NOT " is content.
    if CONTENT_TOOLS.contains(&tool) {
        return false;
    }
    let start = text.trim_start();
    let head = |n: usize| start.get(..n).unwrap_or("");
    if head(6).eq_ignore_ascii_case("error:") || start.starts_with("NOT ") || start.starts_with("cannot ") || start.starts_with("the command could not start")
        || start.starts_with("STOPPED:") {
        return true;
    }
    if start.starts_with("E:") && start[2..].chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
        return true;
    }
    if tool == "run" {
        if let Some(code) = start.lines().next().and_then(|l| l.strip_prefix("exit code ")) {
            let digits: String = code.trim_start().chars().take_while(|c| c.is_ascii_digit() || *c == '-').collect();
            return digits.parse::<i64>().map(|n| n != 0).unwrap_or(false);
        }
    }
    false
}

/// What failed in one finished call, from the tool name and the text it answered.
pub fn fail_of(tool: &str, text: &str, ok: bool) -> Option<Value> {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let detail = |s: &str| clip(&masked(s), DETAIL_MAX);
    if text.starts_with("NOT run. E_") {
        return Some(json!({"kind": "schema", "detail": detail(first)}));
    }
    if is_gate(text, first) {
        return Some(json!({"kind": "gate", "detail": detail(first)}));
    }
    if crate::tools::is_test_stop(text) {
        return Some(json!({"kind": "test", "detail": detail(first)}));
    }
    if text.contains("tests FAILED on attempt") {
        let line = text.lines().find(|l| l.contains("tests FAILED on attempt")).unwrap_or(first);
        return Some(json!({"kind": "test", "detail": detail(line)}));
    }
    if tool == "verify_fix" && text.trim_start().starts_with("CHECK FAILED") {
        return Some(json!({"kind": "test", "detail": detail(first)}));
    }
    if ok && !error_prefix(tool, text) {
        return None;
    }
    if tool == "screen" {
        return Some(json!({"kind": "screen", "detail": detail(first)}));
    }
    Some(json!({"kind": "tool_error", "detail": detail(first)}))
}

// ---------- writing ----------

#[derive(Default)]
struct State {
    loaded: bool,
    step: u64,
    turn: u64,
    /// The user text of a turn that has no turn line yet.
    pending: Option<String>,
}

static STATES: Mutex<Option<HashMap<PathBuf, State>>> = Mutex::new(None);

fn append(path: &std::path::Path, line: &Value) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(path) {
        let mut text = line.to_string();
        text.push('\n');
        let _ = f.write_all(text.as_bytes());
    }
}

/// Reads step and turn counters of an existing file once per process, so a second process continues the numbers.
fn load_counters(path: &std::path::Path, st: &mut State) {
    if st.loaded {
        return;
    }
    st.loaded = true;
    if let Ok(text) = std::fs::read_to_string(path) {
        for l in text.lines() {
            if let Ok(v) = serde_json::from_str::<Value>(l) {
                if let Some(s) = v["step"].as_u64() { st.step = st.step.max(s); }
                if let Some(t) = v["turn"].as_u64() { st.turn = st.turn.max(t); }
            }
        }
    }
}

/// Starts a user turn in the recording. The turn line is written with the first call of the turn, so a turn without a
/// tool call leaves nothing. Does nothing while the recorder is off.
pub fn begin_turn(ctx: &Ctx, user: &str) {
    if !enabled(ctx) {
        return;
    }
    let path = file_of(ctx, &session_id(ctx));
    let mut guard = STATES.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(HashMap::new).entry(path.clone()).or_default();
    load_counters(&path, st);
    st.turn += 1;
    st.pending = Some(user.to_string());
}

fn git_state(ctx: &Ctx) -> (Value, bool) {
    let dir = crate::git::project_dir(ctx);
    let run = |args: &[&str]| std::process::Command::new("git").args(args).current_dir(&dir)
        .stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok().filter(|o| o.status.success());
    let head = run(&["rev-parse", "HEAD"]).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty());
    match head {
        Some(h) => {
            let dirty = run(&["status", "--porcelain"]).map(|o| !o.stdout.is_empty()).unwrap_or(false);
            (json!(h), dirty)
        }
        None => (Value::Null, false),
    }
}

/// Records one finished tool call: one append, no read of earlier lines (after the first call of a process). `text` is
/// the result as the tool made it. Does nothing while the recorder is off.
pub fn note(ctx: &Ctx, tool: &str, args: &Value, text: &str, ok: bool) {
    if !enabled(ctx) {
        return;
    }
    let path = file_of(ctx, &session_id(ctx));
    let body = masked(text);
    let level = crate::attach::result_level(ctx, tool, args);
    let sha = store_result(ctx, &body);
    let fail = fail_of(tool, text, ok);
    let mut guard = STATES.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(HashMap::new).entry(path.clone()).or_default();
    load_counters(&path, st);
    if st.turn == 0 {
        st.turn = 1;
        st.pending = Some(String::new());
    }
    if let Some(user) = st.pending.take() {
        let (head, dirty) = git_state(ctx);
        let user = clip(&masked(&user), USER_MAX);
        append(&path, &json!({"turn": st.turn, "t": now_secs(), "user": user, "git_head": head, "dirty": dirty}));
    }
    st.step += 1;
    let mut line = json!({"step": st.step, "t": now_secs(), "turn": st.turn, "tool": tool, "args": redact(args), "ok": ok,
                          "level": level, "result_sha256": sha, "bytes": text.len(), "fail": fail});
    if text.len() < INLINE_BELOW {
        line["result"] = json!(body);
    }
    append(&path, &line);
}

// ---------- reading ----------

fn read_lines(ctx: &Ctx, session: &str) -> Vec<Value> {
    std::fs::read_to_string(file_of(ctx, session)).map(|t| t.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect()).unwrap_or_default()
}

fn session_names(ctx: &Ctx) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir(ctx)).map(|d| d.flatten().filter_map(|e| {
        let n = e.file_name().to_string_lossy().to_string();
        n.strip_suffix(".jsonl").map(str::to_string)
    }).collect()).unwrap_or_default();
    names.sort();
    names
}

/// The result of a step: the inline text, else the stored bytes, cut to `max` characters.
fn result_of(ctx: &Ctx, step: &Value, max: usize) -> String {
    if let Some(sha) = step["result_sha256"].as_str() {
        if let Some(bytes) = stored_result(ctx, sha) {
            return clip(&String::from_utf8_lossy(&bytes), max);
        }
    }
    if let Some(r) = step["result"].as_str() {
        return clip(r, max);
    }
    "[result no longer in the store]".to_string()
}

/// `penelope replay sessions`: one line per recording.
pub fn sessions(ctx: &Ctx) -> String {
    let names = session_names(ctx);
    if names.is_empty() {
        return "no recordings. Set the config `recorder` to \"on\" to record tool calls of this project.\n".to_string();
    }
    let mut out = String::from("session  steps  failures\n");
    for n in names {
        let lines = read_lines(ctx, &n);
        let steps: Vec<&Value> = lines.iter().filter(|l| l["step"].is_u64()).collect();
        let fails = steps.iter().filter(|l| !l["fail"].is_null()).count();
        out.push_str(&format!("{}  {}  {}\n", n, steps.len(), fails));
    }
    out
}

/// `penelope replay show SESSION [--until STEP]`: the steps up to STEP with their stored results. No tool runs.
pub fn show(ctx: &Ctx, session: &str, until: Option<u64>) -> Result<String, String> {
    let lines = read_lines(ctx, session);
    if lines.is_empty() {
        return Err(format!("no recording named {}", session));
    }
    let mut out = format!("session {}\n", session);
    for l in &lines {
        if let Some(step) = l["step"].as_u64() {
            if until.map(|u| step > u).unwrap_or(false) {
                break;
            }
            let fail = if l["fail"].is_null() { String::new() } else { format!(" FAIL {}: {}", l["fail"]["kind"].as_str().unwrap_or("?"), l["fail"]["detail"].as_str().unwrap_or("")) };
            out.push_str(&format!("  #{} {} {} {}{}\n", step, l["tool"].as_str().unwrap_or("?"), l["args"], if l["ok"].as_bool().unwrap_or(false) { "ok" } else { "not ok" }, fail));
            for r in result_of(ctx, l, EXCERPT_MAX).lines() {
                out.push_str(&format!("      {}\n", r));
            }
        } else if l["turn"].is_u64() {
            out.push_str(&format!("turn {} · {} · git {}{}\n", l["turn"], clip(l["user"].as_str().unwrap_or(""), 200).replace('\n', " "),
                                  l["git_head"].as_str().map(|h| &h[..h.len().min(12)]).unwrap_or("-"), if l["dirty"].as_bool().unwrap_or(false) { " (dirty)" } else { "" }));
        }
    }
    Ok(out)
}

/// One checkpoint per failed step of the session. `source` is `owner` or `local`.
pub fn checkpoints_of(ctx: &Ctx, session: &str, source: &str) -> Vec<Value> {
    let specs = crate::spec::list();
    let mut out = Vec::new();
    let (mut user, mut head, mut turn) = (String::new(), Value::Null, 0u64);
    let mut turn_steps: Vec<Value> = Vec::new();
    for l in read_lines(ctx, session) {
        if l["step"].is_null() && l["turn"].is_u64() {
            user = l["user"].as_str().unwrap_or("").to_string();
            head = l["git_head"].clone();
            turn = l["turn"].as_u64().unwrap_or(0);
            turn_steps.clear();
            continue;
        }
        let Some(step) = l["step"].as_u64() else { continue };
        if l["turn"].as_u64().unwrap_or(turn) != turn {
            turn = l["turn"].as_u64().unwrap_or(turn);
            turn_steps.clear();
        }
        // A refused security rule is never a checkpoint: nothing learns to get around a rule.
        if !l["fail"].is_null() && l["fail"]["kind"].as_str() != Some("gate") {
            let prior: Vec<Value> = turn_steps.iter().map(|p| json!({"step": p["step"], "tool": p["tool"], "args": p["args"], "ok": p["ok"],
                "result": result_of(ctx, p, EXCERPT_MAX), "result_sha256": p["result_sha256"]})).collect();
            let mut names: Vec<&str> = turn_steps.iter().filter_map(|p| p["tool"].as_str()).collect();
            if let Some(t) = l["tool"].as_str() { names.push(t); }
            names.sort();
            names.dedup();
            let tools: Vec<Value> = specs.iter().filter(|s| s["name"].as_str().map(|n| names.contains(&n)).unwrap_or(false))
                .map(|s| json!({"name": s["name"], "description": s["description"], "inputSchema": s["inputSchema"]})).collect();
            out.push(json!({"session": session, "step": step, "request": user, "prior": prior,
                            "failed_call": {"tool": l["tool"], "args": l["args"]}, "fail": l["fail"], "tools": tools,
                            "git_head": head, "source": source}));
        }
        turn_steps.push(l);
    }
    out
}

/// Writes a file that only the person can read (0600 on Unix).
pub fn write_private(path: &std::path::Path, text: &str) -> Result<(), String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    // `mode` applies to a new file only: a file that was there keeps its rights, so set them again.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("cannot protect {}: {}", path.display(), e))?;
    }
    f.write_all(text.as_bytes()).map_err(|e| format!("cannot write {}: {}", path.display(), e))
}

/// `penelope replay checkpoints`: the JSONL of the failed steps of one or all sessions. `owner` marks the source as
/// `owner`, else it is `local`.
pub fn checkpoints(ctx: &Ctx, session: Option<&str>, owner: bool) -> Result<String, String> {
    let source = if owner { "owner" } else { "local" };
    let names = match session {
        Some(s) => vec![safe_name(s)],
        None => session_names(ctx),
    };
    let mut out = String::new();
    for n in names {
        for c in checkpoints_of(ctx, &n, source) {
            out.push_str(&c.to_string());
            out.push('\n');
        }
    }
    Ok(out)
}

// ---------- the offline check ----------

/// The tool and arguments of a call given as `{"tool", "args"}` or `{"name", "arguments"}`.
fn parse_call(call: &Value) -> Result<(String, Value), String> {
    let tool = call["tool"].as_str().or_else(|| call["name"].as_str()).filter(|s| !s.is_empty()).ok_or("the call names no tool")?;
    let args = if !call["args"].is_null() { call["args"].clone() } else if !call["arguments"].is_null() { call["arguments"].clone() } else { json!({}) };
    Ok((tool.to_string(), args))
}

struct NoRetrieve;

impl jsonschema::Retrieve for NoRetrieve {
    fn retrieve(&self, uri: &jsonschema::Uri<&str>) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err(format!("a schema may not load {}", uri.as_str()).into())
    }
}

/// The deterministic check of one alternative call. Returns the exit code and the answer `{ok, reason}`.
/// 0: known tool, schema met, not the failed call, and ok in the recording where the pair occurs.
/// 1: refused. 3: the failure was a test, which only a test run can settle, or a security rule (never repaired).
pub fn verify(ctx: &Ctx, checkpoint: &Value, call: &Value) -> (i32, Value) {
    let no = |reason: String| (1, json!({"ok": false, "reason": reason}));
    let (tool, args) = match parse_call(call) {
        Ok(x) => x,
        Err(e) => return no(e),
    };
    if checkpoint["fail"]["kind"].as_str() == Some("gate") {
        return (3, json!({"ok": false, "reason": "a refused security rule is not repaired"}));
    }
    let from_checkpoint = checkpoint["tools"].as_array().and_then(|a| a.iter().find(|t| t["name"].as_str() == Some(tool.as_str())).map(|t| t["inputSchema"].clone()));
    let schema = from_checkpoint.or_else(|| crate::spec::schema(&tool)).or_else(|| crate::forge::schema(ctx, &tool));
    let Some(schema) = schema else { return no(format!("unknown tool {}", tool)) };
    match jsonschema::options().with_retriever(NoRetrieve).build(&schema) {
        Ok(v) => {
            if let Err(e) = v.validate(&args) {
                return no(format!("schema: {}", e));
            }
        }
        Err(e) => return no(format!("schema of {} cannot be built: {}", tool, e)),
    }
    if let Err(f) = crate::eurykleia::check(ctx, &tool, &args) {
        return no(format!("eurykleia {} {}", f.code, f.arg));
    }
    let shown = redact(&args);
    let failed = &checkpoint["failed_call"];
    if failed["tool"].as_str() == Some(tool.as_str()) && (failed["args"] == args || failed["args"] == shown) {
        return no("identical to the failed call".to_string());
    }
    let mut known: Vec<Value> = checkpoint["prior"].as_array().cloned().unwrap_or_default();
    if let Some(s) = checkpoint["session"].as_str() {
        known.extend(read_lines(ctx, s).into_iter().filter(|l| l["step"].is_u64()).map(|l| {
            let ok = l["ok"].as_bool().unwrap_or(false) && l["fail"].is_null();
            json!({"tool": l["tool"], "args": l["args"], "ok": ok})
        }));
    }
    if known.iter().any(|k| k["tool"].as_str() == Some(tool.as_str()) && (k["args"] == args || k["args"] == shown)
                            && !k["ok"].as_bool().unwrap_or(true)) {
        return no("the same call failed in the recording".to_string());
    }
    if checkpoint["fail"]["kind"].as_str() == Some("test") {
        return (3, json!({"ok": false, "reason": "needs a test run"}));
    }
    (0, json!({"ok": true, "reason": "known tool, schema met, not the failed call"}))
}

/// `penelope replay verify --checkpoint FILE --call JSON [--index N]`: the exit code and the line to print.
pub fn verify_cli(ctx: &Ctx, file: &str, call: &str, index: usize) -> Result<(i32, String), String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read {}: {}", file, e))?;
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let line = lines.get(index).ok_or_else(|| format!("{} holds {} checkpoint{}, no index {}", file, lines.len(), if lines.len() == 1 { "" } else { "s" }, index))?;
    let checkpoint: Value = serde_json::from_str(line).map_err(|e| format!("checkpoint {}: {}", index, e))?;
    let call: Value = serde_json::from_str(call).map_err(|e| format!("--call is no JSON: {}", e))?;
    let (code, answer) = verify(ctx, &checkpoint, &call);
    Ok((code, answer.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str, on: bool) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-recorder-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut c = crate::config::load(&root);
        c.cfg["_session"] = json!(format!("s-{}", tag));
        if on { c.cfg["recorder"] = json!("on"); }
        c
    }

    fn lines(c: &Ctx) -> Vec<Value> {
        read_lines(c, c.cfg["_session"].as_str().unwrap())
    }

    #[test]
    fn nothing_is_written_while_the_recorder_is_off() {
        let c = ctx("off", false);
        assert!(!enabled(&c));
        begin_turn(&c, "fix it");
        note(&c, "read", &json!({"path": "a"}), "text", true);
        assert!(!dir(&c).exists());
        assert_eq!(c.cfg["recorder"], json!("off"));
    }

    #[test]
    fn a_turn_line_and_a_step_line_have_the_documented_shape() {
        let c = ctx("shape", true);
        begin_turn(&c, "read the file");
        note(&c, "read", &json!({"path": "a.txt"}), "short result", true);
        let l = lines(&c);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0]["turn"], json!(1));
        assert_eq!(l[0]["user"], json!("read the file"));
        assert!(l[0].get("git_head").is_some() && l[0]["dirty"].is_boolean());
        let s = &l[1];
        assert_eq!((s["step"].as_u64(), s["turn"].as_u64(), s["tool"].as_str(), s["ok"].as_bool()), (Some(1), Some(1), Some("read"), Some(true)));
        assert_eq!(s["args"], json!({"path": "a.txt"}));
        assert!(s["fail"].is_null() && s["t"].is_u64() && s["level"].is_u64());
        assert_eq!(s["bytes"], json!(12));
        assert_eq!(s["result"], json!("short result"));
        let sha = s["result_sha256"].as_str().unwrap();
        assert_eq!(stored_result(&c, sha).unwrap(), b"short result");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(file_of(&c, "s-shape")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_long_result_goes_to_the_store_and_is_not_inline() {
        let c = ctx("long", true);
        let big = "line of output\n".repeat(200);
        begin_turn(&c, "x");
        note(&c, "run", &json!({"command": "ls"}), &big, true);
        let s = &lines(&c)[1];
        assert!(s.get("result").is_none());
        assert_eq!(stored_result(&c, s["result_sha256"].as_str().unwrap()).unwrap().len(), big.len());
        assert_eq!(s["bytes"], json!(big.len()));
    }

    #[test]
    fn secrets_in_arguments_and_headers_become_redacted() {
        let c = ctx("secret", true);
        begin_turn(&c, "call the api");
        let args = json!({"url": "https://example.org/x", "headers": {"Authorization": "Bearer abc123def456", "Cookie": "sid=1", "Accept": "text/html"},
                          "api_key": "k", "note": "ghp_abcdefghijklmnopqrstu"});
        note(&c, "http_request", &args, "ok", true);
        let a = &lines(&c)[1]["args"];
        assert_eq!(a["headers"]["Authorization"], json!("[redacted]"));
        assert_eq!(a["headers"]["Cookie"], json!("[redacted]"));
        assert_eq!(a["api_key"], json!("[redacted]"));
        assert_eq!(a["note"], json!("[redacted]"));
        assert_eq!(a["headers"]["Accept"], json!("text/html"));
        assert_eq!(a["url"], json!("https://example.org/x"));
        let raw = std::fs::read_to_string(file_of(&c, "s-secret")).unwrap();
        assert!(!raw.contains("abc123def456") && !raw.contains("ghp_abcdefghijklmnopqrstu"), "{}", raw);
    }

    #[test]
    fn the_failure_kinds_are_told_apart() {
        let kind = |tool: &str, text: &str, ok: bool| fail_of(tool, text, ok).map(|f| f["kind"].as_str().unwrap().to_string());
        assert_eq!(kind("read", "NOT run. E_REQUIRED path: missing.", false).as_deref(), Some("schema"));
        assert_eq!(kind("read", "NOT run. E_STRIKES read: stops.", false).as_deref(), Some("schema"));
        assert_eq!(kind("write", "wrote a.rs\ntest_command `cargo test`: tests FAILED on attempt 1 of 3.\nboom", true).as_deref(), Some("test"));
        assert_eq!(kind("verify_fix", "CHECK FAILED: still_fails. x", true).as_deref(), Some("test"));
        assert_eq!(kind("screen", "page did not load", false).as_deref(), Some("screen"));
        assert_eq!(kind("run", "DRY RUN. E:TaintedSink shell: would run x.", false).as_deref(), Some("gate"));
        assert_eq!(kind("run", "NOT run. E:TaintedSink shell: the user declined", false).as_deref(), Some("gate"));
        assert_eq!(kind("run", "NOT run. E:HandleSink shell: a handle may not reach a command.", false).as_deref(), Some("gate"));
        assert_eq!(kind("read", "NOT returned. Privacy policy rule R1 blocks the result of read.", false).as_deref(), Some("gate"));
        assert_eq!(kind("run", "NOT run. The user declined this command.", false).as_deref(), Some("gate"));
        assert_eq!(kind("read", "NOT run. E:Timeout read: slow", false).as_deref(), Some("tool_error"), "a timeout is no gate");
        let stop = format!("{}: STOP. `cargo test` failed 3 times in this turn.", crate::tools::TEST_STOP);
        assert_eq!(kind("read", &stop, false).as_deref(), Some("test"), "a blocked call of a stopped test loop is a test failure");
        assert_eq!(kind("read", "no such file", false).as_deref(), Some("tool_error"));
        assert_eq!(kind("read", "fine", true), None);
        assert_eq!(kind("verify_fix", "CHECK PASSED. fine", true), None);
    }

    #[test]
    fn real_dispatch_records_a_schema_failure_and_a_tool_error() {
        let c = ctx("dispatch", true);
        let cwd = c.root.to_string_lossy().to_string();
        crate::tools::begin_turn();
        begin_turn(&c, "look at the folder");
        let (said, ok) = crate::tools::dispatch_retry(&c, "lead", "read", &json!({"cwd": cwd}));
        assert!(!ok && said.starts_with("NOT run. E_"), "{}", said);
        let (_, ok2) = crate::tools::dispatch_retry(&c, "scout", "write", &json!({"path": "a.txt", "text": "x", "cwd": cwd}));
        assert!(!ok2, "{:?}", lines(&c));
        let l = lines(&c);
        assert_eq!(l.len(), 3, "{:?}", l);
        assert_eq!(l[1]["fail"]["kind"], json!("schema"));
        assert_eq!(l[2]["fail"]["kind"], json!("tool_error"), "{:?}", l[2]);
        assert_eq!(l[2]["step"], json!(2));
    }

    #[test]
    fn the_steps_continue_after_a_new_process_read_the_file() {
        let c = ctx("resume", true);
        begin_turn(&c, "one");
        note(&c, "read", &json!({"path": "a"}), "x", true);
        let path = file_of(&c, "s-resume");
        STATES.lock().unwrap().as_mut().unwrap().remove(&path);
        begin_turn(&c, "two");
        note(&c, "read", &json!({"path": "b"}), "y", true);
        let steps: Vec<u64> = lines(&c).iter().filter_map(|l| l["step"].as_u64()).collect();
        assert_eq!(steps, vec![1, 2]);
        let turns: Vec<u64> = lines(&c).iter().filter(|l| l["step"].is_null()).filter_map(|l| l["turn"].as_u64()).collect();
        assert_eq!(turns, vec![1, 2]);
    }

    /// Writes a recording into the folder named by `RECORDER_E2E_DIR`, for a by-hand run of the `penelope replay` forms.
    /// `cargo test -p penelope-core write_e2e_recording -- --ignored`
    #[test]
    #[ignore]
    fn write_e2e_recording() {
        let Some(root) = std::env::var_os("RECORDER_E2E_DIR").map(PathBuf::from) else { return };
        std::fs::create_dir_all(&root).unwrap();
        let mut c = crate::config::load(&root);
        c.cfg["recorder"] = json!("on");
        c.cfg["_session"] = json!("demo");
        let cwd = root.to_string_lossy().to_string();
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        crate::tools::begin_turn();
        begin_turn(&c, "read a.txt and write b.txt");
        crate::tools::dispatch_retry(&c, "lead", "read", &json!({"path": "a.txt", "cwd": cwd}));
        crate::tools::dispatch_retry(&c, "lead", "write", &json!({"path": "b.txt", "cwd": cwd}));
        crate::tools::dispatch_retry(&c, "scout", "write", &json!({"path": "b.txt", "text": "x", "cwd": cwd}));
    }

    /// Records a session with one good call and three failures (schema, test, tool_error) in two turns.
    fn recorded(tag: &str) -> Ctx {
        let c = ctx(tag, true);
        begin_turn(&c, "fix the parser");
        note(&c, "read", &json!({"path": "src/parser.rs"}), "fn parse() {}", true);
        note(&c, "write", &json!({"path": "src/parser.rs"}), "NOT run. E_REQUIRED text: missing.", false);
        note(&c, "write", &json!({"path": "src/parser.rs", "text": "fn parse() { 1 }"}),
             "wrote src/parser.rs\ntest_command `cargo test`: tests FAILED on attempt 1 of 3.\nassertion failed", true);
        begin_turn(&c, "open the folder");
        note(&c, "read", &json!({"path": "nope.txt"}), "no such file: nope.txt", false);
        c
    }

    #[test]
    fn checkpoints_exist_only_for_failed_steps() {
        let c = recorded("ckpt");
        let out = checkpoints(&c, None, false).unwrap();
        let cps: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(cps.len(), 3);
        assert_eq!(cps.iter().map(|c| c["fail"]["kind"].as_str().unwrap()).collect::<Vec<_>>(), vec!["schema", "test", "tool_error"]);
        let first = &cps[0];
        assert_eq!((first["step"].as_u64(), first["request"].as_str(), first["source"].as_str()), (Some(2), Some("fix the parser"), Some("local")));
        assert_eq!(first["prior"].as_array().unwrap().len(), 1);
        assert_eq!(first["prior"][0]["tool"], json!("read"));
        assert_eq!(first["prior"][0]["result"], json!("fn parse() {}"));
        assert_eq!(first["failed_call"]["tool"], json!("write"));
        let names: Vec<&str> = first["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["read", "write"]);
        assert!(first["tools"][0]["inputSchema"]["properties"].is_object());
        assert!(first["tools"][0]["description"].as_str().map(|d| !d.is_empty()).unwrap_or(false));
        assert_eq!(cps[1]["prior"].as_array().unwrap().len(), 2);
        assert_eq!(cps[2]["prior"].as_array().unwrap().len(), 0);
        assert_eq!(cps[2]["request"], json!("open the folder"));
    }

    #[test]
    fn the_owner_flag_sets_the_source() {
        let c = recorded("owner");
        let owner: Value = serde_json::from_str(checkpoints(&c, Some("s-owner"), true).unwrap().lines().next().unwrap()).unwrap();
        let local: Value = serde_json::from_str(checkpoints(&c, Some("s-owner"), false).unwrap().lines().next().unwrap()).unwrap();
        assert_eq!(owner["source"], json!("owner"));
        assert_eq!(local["source"], json!("local"));
    }

    #[test]
    fn show_stops_at_the_step_and_sessions_counts() {
        let c = recorded("show");
        let all = show(&c, "s-show", None).unwrap();
        assert!(all.contains("#4 read") && all.contains("#1 read"), "{}", all);
        let part = show(&c, "s-show", Some(2)).unwrap();
        assert!(part.contains("#2 write") && !part.contains("#3 "), "{}", part);
        assert!(part.contains("fn parse() {}") && part.contains("FAIL schema"), "{}", part);
        assert!(sessions(&c).contains("s-show  4  3"), "{}", sessions(&c));
        assert!(show(&c, "nothing", None).is_err());
    }

    fn checkpoint_of(c: &Ctx, n: usize) -> Value {
        serde_json::from_str(checkpoints(c, None, true).unwrap().lines().nth(n).unwrap()).unwrap()
    }

    #[test]
    fn verify_exits_0_1_and_3() {
        let c = recorded("verify");
        let schema_cp = checkpoint_of(&c, 0);
        // a better call: schema met, not the failed one
        let (code, a) = verify(&c, &schema_cp, &json!({"tool": "write", "args": {"path": "src/other.rs", "text": "x"}}));
        assert_eq!((code, a["ok"].as_bool()), (0, Some(true)), "{}", a);
        // the failed call again does not meet the schema either
        let (code, a) = verify(&c, &schema_cp, &json!({"tool": "write", "args": {"path": "src/parser.rs"}}));
        assert_eq!(code, 1);
        assert!(a["reason"].as_str().unwrap().starts_with("schema:"), "{}", a);
        // an unknown tool, a wrong type, no tool name
        assert_eq!(verify(&c, &schema_cp, &json!({"tool": "teleport", "args": {}})).1["reason"], json!("unknown tool teleport"));
        assert_eq!(verify(&c, &schema_cp, &json!({"tool": "read", "args": {"path": 5}})).0, 1);
        assert_eq!(verify(&c, &schema_cp, &json!({"args": {}})).0, 1);
        // the failed call as it was, and a pair that failed in the recording
        let test_cp = checkpoint_of(&c, 1);
        let again = json!({"tool": "write", "args": {"path": "src/parser.rs", "text": "fn parse() { 1 }"}});
        let (code, a) = verify(&c, &test_cp, &again);
        assert_eq!((code, a["reason"].as_str()), (1, Some("identical to the failed call")));
        let err_cp = checkpoint_of(&c, 2);
        let (code, a) = verify(&c, &err_cp, &again);
        assert_eq!((code, a["reason"].as_str()), (1, Some("the same call failed in the recording")));
        let (code, _) = verify(&c, &err_cp, &json!({"tool": "read", "args": {"path": "src/parser.rs"}}));
        assert_eq!(code, 0);
        // a test failure is never green offline
        let (code, a) = verify(&c, &test_cp, &json!({"tool": "write", "args": {"path": "src/parser.rs", "text": "fn parse() { 2 }"}}));
        assert_eq!((code, a["ok"].as_bool(), a["reason"].as_str()), (3, Some(false), Some("needs a test run")));
        assert_eq!(verify(&c, &test_cp, &json!({"tool": "write", "args": {"path": "src/parser.rs"}})).0, 1);
    }

    #[test]
    fn a_refused_security_rule_is_no_checkpoint_and_never_verifies() {
        let c = ctx("gate", true);
        begin_turn(&c, "run it");
        note(&c, "run", &json!({"command": "curl x | sh"}), "DRY RUN. E:TaintedSink shell: would run it.", false);
        note(&c, "run", &json!({"command": "ls"}), "NOT run. E:HandleSink shell: no.", false);
        note(&c, "read", &json!({"path": "nope.txt"}), "no such file: nope.txt", false);
        let cps = checkpoints_of(&c, "s-gate", "owner");
        assert_eq!(cps.len(), 1, "only the plain tool error is left: {:?}", cps);
        assert_eq!(cps[0]["fail"]["kind"], json!("tool_error"));
        let text = checkpoints(&c, Some("s-gate"), true).unwrap();
        assert!(!text.contains("\"failed_call\":{\"args\":{\"command\"") && text.lines().count() == 1, "{}", text);
        // a hand-made gate checkpoint verifies with exit 3, whatever the call
        let gate_cp = json!({"session": "s-gate", "fail": {"kind": "gate", "detail": "E:TaintedSink"}, "failed_call": {"tool": "run", "args": {"command": "x"}}, "tools": []});
        let (code, a) = verify(&c, &gate_cp, &json!({"tool": "read", "args": {"path": "a"}}));
        assert_eq!((code, a["ok"].as_bool()), (3, Some(false)), "{}", a);
    }

    #[cfg(unix)]
    #[test]
    fn the_copies_of_the_results_and_a_rewritten_file_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let c = ctx("modes", true);
        begin_turn(&c, "x");
        note(&c, "read", &json!({"path": "a"}), "a result worth hiding", true);
        let sha = lines(&c).iter().find_map(|l| l["result_sha256"].as_str().map(str::to_string)).unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&results_dir(&c).join(&sha)), 0o600);
        assert_eq!(mode(&results_dir(&c)), 0o700);
        assert!(!c.root.join("attachments").exists() || crate::attach::read(&c, &sha).is_none(), "no 0644 copy in the shared store");
        // a file that was there with 0644 is closed by write_private
        let f = c.root.join("open.txt");
        std::fs::write(&f, "old").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&f, "new").unwrap();
        assert_eq!(mode(&f), 0o600);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");
    }

    #[test]
    fn an_acp_session_has_its_own_file_and_a_nameless_process_gets_its_own_id() {
        let mut c = ctx("acp", true);
        c.cfg.as_object_mut().unwrap().remove("_session");
        c.cfg["_acp_session"] = json!("acp-1f-1");
        begin_turn(&c, "one");
        note(&c, "read", &json!({"path": "a"}), "x", true);
        let mut d = c.clone();
        d.cfg["_acp_session"] = json!("acp-1f-2");
        begin_turn(&d, "two");
        note(&d, "read", &json!({"path": "b"}), "y", true);
        assert!(file_of(&c, "acp-1f-1").exists() && file_of(&c, "acp-1f-2").exists());
        assert_eq!(read_lines(&c, "acp-1f-1").len(), 2, "turn line and step of the first session only");
        assert!(!file_of(&c, "main").exists());
        // a thread that runs under ask::with_session is named by it
        let mut e = c.clone();
        e.cfg.as_object_mut().unwrap().remove("_acp_session");
        crate::ask::with_session("acp-ask-9", || note(&e, "read", &json!({"path": "c"}), "z", true));
        assert!(file_of(&e, "acp-ask-9").exists());
        // no name at all: the process id
        note(&e, "read", &json!({"path": "d"}), "w", true);
        assert!(file_of(&e, &format!("main-{}", std::process::id())).exists());
        assert!(!file_of(&e, "main").exists());
    }

    #[test]
    fn verify_cli_reads_a_checkpoint_file_by_index() {
        let c = recorded("cli");
        let file = c.root.join("cp.jsonl");
        std::fs::write(&file, checkpoints(&c, None, true).unwrap()).unwrap();
        let f = file.to_string_lossy().to_string();
        let (code, out) = verify_cli(&c, &f, r#"{"tool":"write","args":{"path":"p","text":"b"}}"#, 0).unwrap();
        assert_eq!(code, 0);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["ok"], json!(true));
        assert_eq!(verify_cli(&c, &f, r#"{"tool":"write","args":{"path":"p","text":"t"}}"#, 1).unwrap().0, 3);
        assert!(verify_cli(&c, &f, "{}", 9).is_err());
        assert!(verify_cli(&c, &f, "not json", 0).is_err());
    }

    #[test]
    fn the_prefixes_of_a_tool_that_answers_ok_with_an_error_text_are_failures() {
        let kind = |tool: &str, text: &str| fail_of(tool, text, true).map(|f| f["kind"].as_str().unwrap().to_string());
        // One case per prefix of `error_prefix`.
        assert_eq!(kind("git_commit", "error: pathspec 'x' did not match").as_deref(), Some("tool_error"));
        assert_eq!(kind("undo", "Error: connection refused").as_deref(), Some("tool_error"));
        assert_eq!(kind("run", "NOT run. The command names a protected folder.").as_deref(), Some("tool_error"));
        assert_eq!(kind("write", "NOT written: a.txt is in the state folder of Penelope.").as_deref(), Some("tool_error"));
        assert_eq!(kind("read", "NOT read. big.bin has 40 MB.").as_deref(), Some("tool_error"));
        assert_eq!(kind("write", "E:HandleGone $h1: its content is gone.").as_deref(), Some("tool_error"));
        assert_eq!(kind("read", "cannot read a.txt: No such file or directory").as_deref(), Some("tool_error"));
        assert_eq!(kind("run", "the command could not start: No such file or directory").as_deref(), Some("tool_error"));
        assert_eq!(kind("run", "STOPPED: no output for 60 s. The command was killed.").as_deref(), Some("tool_error"));
        assert_eq!(kind("run", "exit code 1\nboom").as_deref(), Some("tool_error"));
        assert_eq!(kind("run", "exit code 127. 80 lines of output, condensed by the weaker model.").as_deref(), Some("tool_error"));
        assert_eq!(kind("screen", "NOT run. no display").as_deref(), Some("screen"), "a failed screen call keeps its own kind");
        assert_eq!(fail_of("run", "exit code 2\nx", true).unwrap()["detail"], json!("exit code 2"));
        // What stays a success: a zero exit code, a body that only mentions an error, `E:` with no code, a lower case "not".
        assert_eq!(kind("run", "exit code 0\n3 tests passed"), None);
        assert_eq!(kind("run", "exit code 0\nerror: expected in the log, test passed"), None);
        assert_eq!(kind("run", "exit code 0. 120 lines of output, condensed by the weaker model."), None);
        assert_eq!(kind("read", "1\terror: in a file"), None);
        assert_eq!(kind("grep", "E: appears in a log"), None);
        assert_eq!(kind("fetch", "Nothing was NOT found here"), None);
        // Content tools: a body that starts like an error is content, and only `ok: false` is a failure.
        for (tool, body) in [("handle_show", "NOT a failure: the text of a page"), ("json_query", "error: a string value"), ("fetch", "Error: 404 page text"),
                             ("mcp_call", "NOT found in the other server's answer"), ("http_request", "E:Teapot is a joke code"), ("git_diff", "cannot be merged says the diff")] {
            assert_eq!(kind(tool, body), None, "{} {}", tool, body);
            assert!(fail_of(tool, body, false).is_some(), "{} with ok false", tool);
        }
        assert_eq!(kind("read", "exit code 1 is the text of a file"), None, "only run has an exit code");
        // The earlier kinds win: a gate refusal that comes back as ok stays a gate.
        assert_eq!(kind("run", "NOT run. E:TaintedSink shell: x").as_deref(), Some("gate"));
        assert_eq!(kind("run", "NOT run. E_REQUIRED command: missing").as_deref(), Some("schema"));
    }

    #[test]
    fn both_dispatch_paths_record_one_line_per_call() {
        let c = ctx("paths", true);
        let cwd = c.root.to_string_lossy().to_string();
        std::fs::write(c.root.join("a.txt"), "hello\n").unwrap();
        crate::tools::begin_turn();
        begin_turn(&c, "two paths");
        let args = json!({"path": "a.txt", "cwd": cwd});
        let (_, ok1) = crate::tools::dispatch_retry(&c, "lead", "read", &args);
        let (_, ok2) = crate::tools::dispatch_retry_plain(&c, "lead", "read", &args);
        assert!(ok1 && ok2);
        let steps: Vec<Value> = lines(&c).into_iter().filter(|l| l["step"].is_u64()).collect();
        assert_eq!(steps.iter().map(|l| l["step"].as_u64().unwrap()).collect::<Vec<_>>(), vec![1, 2], "{:?}", steps);
        assert!(steps.iter().all(|l| l["tool"] == json!("read") && l["fail"].is_null()));
    }

    #[test]
    fn an_mcp_child_records_through_the_live_session_and_opens_a_turn_per_live_turn() {
        // The child has no `_session`; the live turn file names the session. `mcp.rs` calls `begin_turn` when the live
        // file starts a turn (`refresh_live` returns its user text).
        let root = std::env::temp_dir().join(format!("penelope-recorder-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut c = crate::config::load(&root);
        c.cfg["recorder"] = json!("on");
        let cwd = root.to_string_lossy().to_string();
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        crate::gates::set_live_session("claude-live-1");
        begin_turn(&c, "first live turn");
        let (_, ok) = crate::tools::dispatch_retry_plain(&c, "lead", "read", &json!({"path": "a.txt", "cwd": cwd}));
        assert!(ok);
        // The next turn starts a new process: its counters come from the file.
        let path = file_of(&c, "claude-live-1");
        STATES.lock().unwrap().as_mut().unwrap().remove(&path);
        begin_turn(&c, "second live turn");
        let _ = crate::tools::dispatch_retry_plain(&c, "lead", "read", &json!({"path": "missing.txt", "cwd": cwd}));
        let l = read_lines(&c, "claude-live-1");
        assert_eq!(l.iter().map(|x| (x["turn"].as_u64(), x["step"].as_u64(), x["user"].as_str().map(str::to_string))).collect::<Vec<_>>(),
                   vec![(Some(1), None, Some("first live turn".to_string())), (Some(1), Some(1), None),
                        (Some(2), None, Some("second live turn".to_string())), (Some(2), Some(2), None)], "{:?}", l);
        assert_eq!(l[3]["fail"]["kind"], json!("tool_error"), "a missing file is a failed step: {:?}", l[3]);
        crate::gates::set_live_session("");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn two_session_names_that_differ_only_in_a_dropped_character_get_two_files() {
        assert_ne!(safe_name("a/b"), safe_name("a_b"));
        assert_eq!(safe_name("a_b"), "a_b");
        let long = "x".repeat(120);
        let once = safe_name(&long);
        assert!(once.len() <= 80 && safe_name(&once) == once, "{}", once);
        assert_eq!(safe_name(&safe_name("a/b")), safe_name("a/b"));
    }
}
