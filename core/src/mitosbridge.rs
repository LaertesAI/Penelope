//! Mitos Bridge: Mitos version 2 in front of any MCP server (docs/MITOS-BRIDGE.md).
//!
//! The bridge starts the server as a child over stdio and speaks MCP plus Mitos to its own clients. A client that
//! announces `laertes/mitos` gets the tool index, `mitos/describe`, a list hash over the child's full specs, an origin
//! level on every result and attachments by reference. `mitos/batch` runs a list of calls as one job. In shared mode
//! many clients use one bridge over a local socket: read-only tools run in parallel, every other call goes through one
//! ordered write queue.
//!
//! A child that already announces version 2 with `batch` and `shared` needs none of this. The bridge sees that in the
//! handshake and copies the lines between the client and a fresh copy of the child unchanged.

use crate::config::Ctx;
use crate::mitos::{self, EXTENSION_ID};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The Mitos version the bridge speaks to its clients.
pub const BRIDGE_VERSION: u64 = 2;
const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one call may take on the child unless `--timeout` says otherwise.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a child gets to leave after its stdin is closed before it is killed.
const STOP_WAIT: Duration = Duration::from_millis(800);

/// The manifest the bridge announces. `shared` is only claimed when the bridge serves a socket.
pub fn manifest(shared: bool) -> Value {
    let mut features = vec!["index", "describe", "listHash", "origin", "attachments", "batch"];
    if shared {
        features.push("shared");
    }
    json!({"version": BRIDGE_VERSION, "features": features})
}

/// True when a manifest announces version 2 or later with the features `batch` and `shared`: a server that does all
/// of this itself.
pub fn is_bridge_grade(manifest: &Value) -> bool {
    let has = |f: &str| manifest["features"].as_array().map(|a| a.iter().any(|x| x == f)).unwrap_or(false);
    manifest["version"].as_u64().unwrap_or(0) >= BRIDGE_VERSION && has("batch") && has("shared")
}

fn manifest_of(initialize_result: &Value) -> Option<Value> {
    let caps = &initialize_result["capabilities"];
    caps["experimental"].get(EXTENSION_ID).or_else(|| caps["extensions"].get(EXTENSION_ID)).filter(|v| v.is_object()).cloned()
}

/// Everything `penelope mitos bridge` can set.
#[derive(Clone, Debug)]
pub struct Options {
    pub command: String,
    pub args: Vec<String>,
    /// `--shared NAME`: serve many clients on a local socket under `.penelope/mitos/NAME`.
    pub shared: Option<String>,
    /// `--pool N`: copies of the child for parallel read-only calls.
    pub pool: usize,
    /// `--jobs DIR`: where job documents live.
    pub jobs: Option<PathBuf>,
    /// `--trust 0|1`: the origin level of the child's results.
    pub trust: u8,
    /// `--timeout SECONDS`: the longest one call may take on the child.
    pub timeout: Duration,
}

impl Options {
    pub fn new(command: &str, args: &[String]) -> Options {
        Options { command: command.to_string(), args: args.to_vec(), shared: None, pool: 1, jobs: None, trust: 0, timeout: DEFAULT_CALL_TIMEOUT }
    }
}

// ---------- the child ----------

/// One answer of the child: a result, or a JSON-RPC error of a child that is still alive.
enum Answer {
    Ok(Value),
    Rpc(i64, String),
}

/// One child MCP server over stdio and the thread that reads its answers.
struct Child {
    process: std::process::Child,
    input: Option<std::process::ChildStdin>,
    rx: Receiver<(u64, Value)>,
    next: u64,
    alive: bool,
    /// The result of `initialize`.
    hello: Value,
}

impl Child {
    /// Starts the command, runs the handshake and returns the live child. `changed` is set when the child sends
    /// `notifications/tools/list_changed`.
    fn spawn(opts: &Options, changed: &Arc<AtomicBool>) -> Result<Child, String> {
        let mut process = Command::new(&opts.command).args(&opts.args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .spawn().map_err(|e| format!("cannot start {}: {}", opts.command, e))?;
        let (Some(input), Some(stdout)) = (process.stdin.take(), process.stdout.take()) else {
            let _ = process.kill();
            let _ = process.wait();
            return Err(format!("{} has no stdin or stdout", opts.command));
        };
        let (tx, rx) = channel();
        let flag = changed.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
                if let Some(method) = v["method"].as_str() {
                    // A notification or a request of the child. The bridge answers none of them.
                    if method == "notifications/tools/list_changed" {
                        flag.store(true, Ordering::SeqCst);
                    }
                    continue;
                }
                let Some(id) = v["id"].as_u64() else { continue };
                if tx.send((id, v)).is_err() {
                    break;
                }
            }
        });
        let mut child = Child { process, input: Some(input), rx, next: 0, alive: true, hello: Value::Null };
        // The manifest has no features: a Mitos child gives the full list and keeps results inline, and the bridge
        // adds the index and the attachments itself.
        let params = json!({"protocolVersion": "2025-06-18",
            "capabilities": {"experimental": {EXTENSION_ID: {"version": 0, "features": []}}},
            "clientInfo": {"name": "penelope-mitos-bridge", "version": env!("CARGO_PKG_VERSION")}});
        match child.request("initialize", params, INIT_TIMEOUT)? {
            Answer::Ok(hello) => child.hello = hello,
            Answer::Rpc(_, e) => return Err(format!("{} refused initialize: {}", opts.command, e)),
        }
        child.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}))?;
        Ok(child)
    }

    fn write(&mut self, value: &Value) -> Result<(), String> {
        let Some(input) = self.input.as_mut() else {
            self.alive = false;
            return Err("the child has no input".to_string());
        };
        if let Err(e) = input.write_all(format!("{}\n", value).as_bytes()).and_then(|_| input.flush()) {
            self.alive = false;
            return Err(format!("the child stopped reading: {}", e));
        }
        Ok(())
    }

    /// Sends one request and waits for its answer. An error here is a failure of the transport: the child is marked
    /// dead and the caller starts a new one for the next call.
    fn request(&mut self, method: &str, params: Value, wait: Duration) -> Result<Answer, String> {
        if !self.alive {
            return Err("the child is not running".to_string());
        }
        self.next += 1;
        let id = self.next;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok((got, value)) if got == id => {
                    if let Some(e) = value.get("error") {
                        let message = e["message"].as_str().map(str::to_string).unwrap_or_else(|| e.to_string());
                        return Ok(Answer::Rpc(e["code"].as_i64().unwrap_or(-32603), message));
                    }
                    return Ok(Answer::Ok(value["result"].clone()));
                }
                Ok(_) => continue, // the answer to a request that timed out earlier
                Err(RecvTimeoutError::Timeout) => {
                    self.alive = false;
                    return Err(format!("the child did not answer {} within {} s", method, wait.as_secs()));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.alive = false;
                    return Err(format!("the child stopped before it answered {}", method));
                }
            }
        }
    }

    /// The full tool specs. A Mitos child may answer `tools/list` with an index; every entry without a schema is
    /// described, so the bridge always holds full specs for the hash.
    fn tools(&mut self) -> Result<Vec<Value>, String> {
        let result = match self.request("tools/list", json!({}), LIST_TIMEOUT)? {
            Answer::Ok(v) => v,
            Answer::Rpc(_, e) => return Err(format!("the child refused tools/list: {}", e)),
        };
        let mut tools = result["tools"].as_array().cloned().unwrap_or_default();
        if manifest_of(&self.hello).is_some() {
            let lazy: Vec<String> = tools.iter().filter(|t| mitos::is_lazy(t)).filter_map(|t| t["name"].as_str().map(str::to_string)).collect();
            if !lazy.is_empty() {
                if let Answer::Ok(described) = self.request("mitos/describe", json!({"names": lazy}), LIST_TIMEOUT)? {
                    for full in described["tools"].as_array().cloned().unwrap_or_default() {
                        if let Some(slot) = tools.iter_mut().find(|t| t["name"] == full["name"]) {
                            *slot = full;
                        }
                    }
                }
            }
        }
        Ok(tools)
    }

    /// Closes stdin, gives a well-behaved child a moment to leave, then kills it.
    fn stop(&mut self) {
        self.alive = false;
        drop(self.input.take());
        let deadline = Instant::now() + STOP_WAIT;
        loop {
            match self.process.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------- the bridge ----------

/// What a call came back as, before the bridge adds its own fields.
enum Raw {
    /// The result object of the child.
    Child(Value),
    /// A refusal or a failure the bridge wrote: a text that starts with `NOT`.
    Refused(String),
    /// A JSON-RPC error of the child, passed on with its code.
    Rpc(i64, String),
}

/// A finished call and the revision of the server after it.
pub struct Executed {
    raw: Raw,
    pub revision: u64,
}

struct WriteJob {
    name: String,
    args: Value,
    if_revision: Option<u64>,
    reply: Sender<Executed>,
}

/// The result of `Bridge::start`.
pub enum Started {
    Bridge(Arc<Bridge>),
    /// The child announced Mitos version 2 with `batch` and `shared`: copy the lines unchanged.
    PassThrough,
}

type Out = Arc<Mutex<Box<dyn Write + Send>>>;

/// What one client announced.
#[derive(Default)]
struct Session {
    mitos: bool,
    attach: bool,
    initialized: bool,
}

pub struct Bridge {
    ctx: Ctx,
    opts: Options,
    specs: RwLock<Vec<Value>>,
    instructions: Option<String>,
    /// One slot per child. `None` means the child is not running and starts on the next call.
    slots: Vec<Mutex<Option<Child>>>,
    changed: Arc<AtomicBool>,
    writes: Mutex<Option<Sender<WriteJob>>>,
    /// Writes waiting in the queue, not counting the one that runs.
    waiting: AtomicUsize,
    writing: AtomicUsize,
    reading: AtomicUsize,
    revision: AtomicU64,
    clients: AtomicUsize,
    stop: AtomicBool,
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn send(out: &Out, value: &Value) {
    let line = format!("{}\n", value);
    let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = w.write_all(line.as_bytes()).and_then(|_| w.flush());
}

impl Bridge {
    /// Starts the child, reads its tools and the pool. A child with the announcement of a bridge gives `PassThrough`.
    pub fn start(ctx: &Ctx, opts: Options) -> Result<Started, String> {
        let changed = Arc::new(AtomicBool::new(false));
        let mut first = Child::spawn(&opts, &changed)?;
        if manifest_of(&first.hello).map(|m| is_bridge_grade(&m)).unwrap_or(false) {
            return Ok(Started::PassThrough);
        }
        let specs = first.tools()?;
        let instructions = first.hello["instructions"].as_str().map(str::to_string);
        let mut slots = vec![Mutex::new(Some(first))];
        for _ in 1..opts.pool.max(1) {
            slots.push(Mutex::new(Some(Child::spawn(&opts, &changed)?)));
        }
        let bridge = Arc::new(Bridge {
            ctx: ctx.clone(), opts, specs: RwLock::new(specs), instructions, slots, changed,
            writes: Mutex::new(None), waiting: AtomicUsize::new(0), writing: AtomicUsize::new(0), reading: AtomicUsize::new(0),
            revision: AtomicU64::new(0), clients: AtomicUsize::new(0), stop: AtomicBool::new(false),
        });
        let (tx, rx) = channel();
        *bridge.writes.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        let worker = bridge.clone();
        std::thread::spawn(move || worker.write_worker(rx));
        Ok(Started::Bridge(bridge))
    }

    /// Stops the write queue and the children. A client that is still connected gets refusals from then on.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        *self.writes.lock().unwrap_or_else(|e| e.into_inner()) = None;
        for slot in &self.slots {
            drop(slot.lock().unwrap_or_else(|e| e.into_inner()).take());
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    fn specs(&self) -> Vec<Value> {
        self.specs.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Reads the tools again when a child said that the list changed, so a swapped description shows in the hash.
    fn refresh_specs(&self) {
        if !self.changed.swap(false, Ordering::SeqCst) {
            return;
        }
        let mut slot = self.acquire_read();
        let fresh = match self.child_in(&mut slot) {
            Ok(child) => child.tools(),
            Err(e) => Err(e),
        };
        drop(slot);
        if let Ok(tools) = fresh {
            *self.specs.write().unwrap_or_else(|e| e.into_inner()) = tools;
        }
    }

    /// `Some(true)` for a tool annotated `readOnlyHint: true`, `Some(false)` for any other known tool.
    fn read_only(&self, name: &str) -> Option<bool> {
        self.specs.read().unwrap_or_else(|e| e.into_inner()).iter().find(|s| s["name"].as_str() == Some(name))
            .map(|s| s["annotations"]["readOnlyHint"] == json!(true))
    }

    /// A free child for a read-only call. The last children are tried first, so the first one stays free for writes.
    fn acquire_read(&self) -> MutexGuard<'_, Option<Child>> {
        loop {
            for slot in self.slots.iter().rev() {
                match slot.try_lock() {
                    Ok(g) => return g,
                    Err(TryLockError::Poisoned(p)) => return p.into_inner(),
                    Err(TryLockError::WouldBlock) => {}
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The live child of a slot; a child that died is started again.
    fn child_in<'a>(&self, slot: &'a mut Option<Child>) -> Result<&'a mut Child, String> {
        if slot.as_ref().map(|c| !c.alive).unwrap_or(true) {
            *slot = None;
            *slot = Some(Child::spawn(&self.opts, &self.changed)?);
        }
        Ok(slot.as_mut().unwrap())
    }

    /// One `tools/call` on one child. The flag says whether the call reached the child, which decides whether it
    /// counts as a write.
    fn dispatch(&self, slot: &mut Option<Child>, name: &str, args: &Value) -> (Raw, bool) {
        let child = match self.child_in(slot) {
            Ok(c) => c,
            Err(e) => return (Raw::Refused(format!("NOT run. The child server could not be started: {}.", e)), false),
        };
        let answer = child.request("tools/call", json!({"name": name, "arguments": args}), self.opts.timeout);
        if !child.alive {
            *slot = None;
        }
        match answer {
            Ok(Answer::Ok(v)) => (Raw::Child(v), true),
            Ok(Answer::Rpc(code, message)) => (Raw::Rpc(code, message), true),
            Err(e) => (Raw::Refused(format!("NOT finished. {}. The call may or may not have taken effect.", e)), true),
        }
    }

    fn run_read(&self, name: &str, args: &Value) -> Executed {
        self.reading.fetch_add(1, Ordering::SeqCst);
        let mut slot = self.acquire_read();
        let (raw, _) = self.dispatch(&mut slot, name, args);
        drop(slot);
        self.reading.fetch_sub(1, Ordering::SeqCst);
        Executed { raw, revision: self.revision() }
    }

    /// The write queue: one worker, one call at a time, in the order the calls arrived.
    fn write_worker(self: Arc<Self>, rx: Receiver<WriteJob>) {
        for job in rx {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            self.writing.store(1, Ordering::SeqCst);
            let current = self.revision();
            let executed = match job.if_revision {
                Some(r) if r < current => Executed {
                    raw: Raw::Refused(format!("NOT run. ifRevision {} is older than the current revision {}. Read the new state, then send the write again with ifRevision {}.", r, current, current)),
                    revision: current,
                },
                _ => {
                    let mut slot = self.slots[0].lock().unwrap_or_else(|e| e.into_inner());
                    let (raw, sent) = self.dispatch(&mut slot, &job.name, &job.args);
                    drop(slot);
                    let revision = if sent { self.bump() } else { self.revision() };
                    Executed { raw, revision }
                }
            };
            self.writing.store(0, Ordering::SeqCst);
            let _ = job.reply.send(executed);
        }
    }

    /// One finished write raises the revision.
    fn bump(&self) -> u64 {
        self.revision.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Queues one call and returns where its result arrives. A read-only call starts at once on a free child; any
    /// other call joins the write queue in the order of this call. An unknown tool is refused here.
    pub fn submit(self: &Arc<Self>, name: &str, args: Value, if_revision: Option<u64>) -> Result<Receiver<Executed>, String> {
        let Some(read_only) = self.read_only(name) else {
            return Err(format!("unknown tool {}", name));
        };
        let (tx, rx) = channel();
        if read_only {
            let me = self.clone();
            let name = name.to_string();
            std::thread::spawn(move || {
                let _ = tx.send(me.run_read(&name, &args));
            });
            return Ok(rx);
        }
        let sender = self.writes.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(sender) = sender else {
            return Err("the bridge is stopping".to_string());
        };
        self.waiting.fetch_add(1, Ordering::SeqCst);
        if sender.send(WriteJob { name: name.to_string(), args, if_revision, reply: tx }).is_err() {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return Err("the bridge is stopping".to_string());
        }
        Ok(rx)
    }

    /// `submit` and wait.
    pub fn execute(self: &Arc<Self>, name: &str, args: Value, if_revision: Option<u64>) -> Executed {
        let stopped = || Executed { raw: Raw::Refused("NOT run. The bridge is stopping.".to_string()), revision: self.revision() };
        match self.submit(name, args, if_revision) {
            Ok(rx) => rx.recv().unwrap_or_else(|_| stopped()),
            Err(e) => Executed { raw: Raw::Refused(format!("NOT run. {}.", e)), revision: self.revision() },
        }
    }

    /// The MCP result of a finished call with the Mitos fields: origin level, revision and, for a client that
    /// announced attachments, a resource link in place of a long text.
    fn finish(&self, tool: &str, done: Executed, attach: bool) -> Result<Value, (i64, String)> {
        let level = self.opts.trust;
        match done.raw {
            Raw::Rpc(code, message) => Err((code, message)),
            Raw::Refused(text) => Ok(json!({"content": [{"type": "text", "text": text}], "isError": true,
                                            "_meta": {EXTENSION_ID: {"l": 1, "revision": done.revision}}})),
            Raw::Child(mut result) => {
                if !result.is_object() {
                    result = json!({"content": []});
                }
                if attach {
                    attach_result(&self.ctx, tool, level, &mut result);
                }
                let mut meta = result["_meta"].as_object().cloned().unwrap_or_default();
                meta.insert(EXTENSION_ID.to_string(), json!({"l": level, "revision": done.revision}));
                result["_meta"] = Value::Object(meta);
                Ok(result)
            }
        }
    }

    // ---------- one client ----------

    /// Serves one client until its input ends. Returns after every call of this client has been answered.
    pub fn serve<R: BufRead, W: Write + Send + 'static>(self: &Arc<Self>, mut input: R, writer: W) {
        let out: Out = Arc::new(Mutex::new(Box::new(writer)));
        let mut session = Session::default();
        let mut responders: Vec<JoinHandle<()>> = Vec::new();
        let mut raw: Vec<u8> = Vec::new();
        loop {
            raw.clear();
            match input.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            responders.retain(|h| !h.is_finished());
            let answer = match std::str::from_utf8(&raw) {
                Ok(line) if line.trim().is_empty() => continue,
                Ok(line) => self.handle(&mut session, &out, line.trim(), &mut responders),
                Err(_) => Some(error(&Value::Null, -32700, "parse error: the line is not valid UTF-8")),
            };
            if let Some(answer) = answer {
                send(&out, &answer);
            }
        }
        for h in responders {
            let _ = h.join();
        }
        if session.initialized {
            self.clients.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// One request line. `None` means no answer now: a notification, or a call whose answer a thread writes later.
    fn handle(self: &Arc<Self>, session: &mut Session, out: &Out, line: &str, responders: &mut Vec<JoinHandle<()>>) -> Option<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => return Some(error(&Value::Null, -32700, "parse error: the line is not JSON")),
        };
        let Some(object) = msg.as_object() else {
            return Some(error(&Value::Null, -32600, "invalid request: not a JSON object"));
        };
        let id = object.get("id").cloned().unwrap_or(Value::Null);
        let method = object.get("method").and_then(Value::as_str);
        if id.is_null() {
            return if method.is_none() { Some(error(&id, -32600, "invalid request: no method")) } else { None };
        }
        let Some(method) = method else {
            return Some(error(&id, -32600, "invalid request: method must be a string"));
        };
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        if !params.is_null() && !params.is_object() {
            return Some(error(&id, -32602, "invalid params: params must be an object"));
        }
        let result = match method {
            "initialize" => {
                session.mitos = mitos::announced(&params);
                session.attach = mitos::attachments_announced(&params);
                if !session.initialized {
                    session.initialized = true;
                    self.clients.fetch_add(1, Ordering::SeqCst);
                }
                let mut hello = json!({
                    "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                    "capabilities": {"tools": {"listChanged": false}, "experimental": {EXTENSION_ID: manifest(self.opts.shared.is_some())}},
                    "serverInfo": {"name": "penelope-mitos-bridge", "version": env!("CARGO_PKG_VERSION")},
                });
                if let Some(text) = &self.instructions {
                    hello["instructions"] = json!(text);
                }
                hello
            }
            "ping" => json!({}),
            "tools/list" => {
                self.refresh_specs();
                mitos::tools_list(&self.specs(), session.mitos)
            }
            "mitos/describe" => {
                if !params["names"].is_array() || params["names"].as_array().unwrap().iter().any(|n| !n.is_string()) {
                    return Some(error(&id, -32602, "invalid params: names must be an array of strings"));
                }
                self.refresh_specs();
                mitos::describe(&self.specs(), &params)
            }
            "mitos/fetch" if session.attach => match crate::attach::fetch(&self.ctx, &params) {
                Ok(answer) => answer,
                Err(e) => return Some(error(&id, -32602, &e)),
            },
            "tools/call" => {
                let Some(name) = params["name"].as_str() else {
                    return Some(error(&id, -32602, "invalid params: name must be a string"));
                };
                let args = match params.get("arguments") {
                    None | Some(Value::Null) => json!({}),
                    Some(v) if v.is_object() => v.clone(),
                    Some(_) => return Some(error(&id, -32602, "invalid params: arguments must be an object")),
                };
                let if_revision = match if_revision_of(&params) {
                    Ok(r) => r,
                    Err(e) => return Some(error(&id, -32602, &e)),
                };
                let rx = match self.submit(name, args, if_revision) {
                    Ok(rx) => rx,
                    Err(e) => return Some(error(&id, -32602, &format!("invalid params: {}", e))),
                };
                let (me, out, name, attach) = (self.clone(), out.clone(), name.to_string(), session.attach);
                responders.push(std::thread::spawn(move || {
                    let done = rx.recv().unwrap_or_else(|_| Executed { raw: Raw::Refused("NOT run. The bridge is stopping.".to_string()), revision: me.revision() });
                    let answer = match me.finish(&name, done, attach) {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        Err((code, message)) => error(&id, code, &message),
                    };
                    send(&out, &answer);
                }));
                return None;
            }
            _ => return Some(error(&id, -32601, "method not found")),
        };
        Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }
}

/// `ifRevision` of a `tools/call`: next to `name`, or in `_meta["laertes/mitos"]`. It never reaches the child.
fn if_revision_of(params: &Value) -> Result<Option<u64>, String> {
    let raw = params.get("ifRevision").or_else(|| params["_meta"][EXTENSION_ID].get("ifRevision")).filter(|v| !v.is_null());
    match raw {
        None => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| "invalid params: ifRevision must be a whole number".to_string()),
    }
}

/// A long text result becomes a resource link, and a long image becomes one too, in the store of this project. The
/// level of the link is the level of the child's results. A refusal and an error stay inline.
fn attach_result(ctx: &Ctx, tool: &str, level: u8, result: &mut Value) {
    let over = crate::attach::threshold(ctx);
    if over == 0 || result["isError"] == json!(true) {
        return;
    }
    let Some(blocks) = result["content"].as_array().cloned() else { return };
    let text: String = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
    let all_text = blocks.iter().all(|b| b["type"] == "text");
    let mut out: Vec<Value> = Vec::new();
    if all_text && text.len() as u64 > over && !text.starts_with("NOT ") {
        match crate::attach::store_text(ctx, tool, level, &text) {
            Ok(att) => out.push(att.resource_link()),
            Err(_) => return,
        }
    } else {
        for block in blocks {
            let bytes = if block["type"] == "image" { block["data"].as_str().and_then(crate::brief::b64_decode) } else { None };
            match bytes.filter(|b| b.len() as u64 > over) {
                Some(data) => {
                    let mime = block["mimeType"].as_str().unwrap_or("application/octet-stream");
                    match crate::attach::store_bytes(ctx, tool, mime, level, &data) {
                        Ok(att) => out.push(att.resource_link()),
                        Err(_) => out.push(block),
                    }
                }
                None => out.push(block),
            }
        }
    }
    result["content"] = Value::Array(out);
}

// ---------- pass-through ----------

/// Copies the lines between a client and a fresh copy of the child, unchanged. Returns when the child's output ends.
pub fn run_passthrough<R: BufRead + Send + 'static, W: Write + Send + 'static>(opts: &Options, mut client_in: R, mut client_out: W) -> Result<(), String> {
    let mut process = Command::new(&opts.command).args(&opts.args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().map_err(|e| format!("cannot start {}: {}", opts.command, e))?;
    let (Some(mut to_child), Some(from_child)) = (process.stdin.take(), process.stdout.take()) else {
        let _ = process.kill();
        let _ = process.wait();
        return Err(format!("{} has no stdin or stdout", opts.command));
    };
    std::thread::spawn(move || {
        let mut line: Vec<u8> = Vec::new();
        loop {
            line.clear();
            match client_in.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if to_child.write_all(&line).and_then(|_| to_child.flush()).is_err() {
                break;
            }
        }
        // The client is gone: closing the child's stdin ends it.
    });
    let mut reader = std::io::BufReader::new(from_child);
    let mut line: Vec<u8> = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if client_out.write_all(&line).and_then(|_| client_out.flush()).is_err() {
            break;
        }
    }
    let _ = process.kill();
    let _ = process.wait();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read;
    use std::path::Path;

    /// The fake children are Python scripts, as in the tests of `mcpclient.rs`. Windows installs python as `python`.
    pub const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

    /// A fake MCP child. Arguments: STATE file, MODE, DESCRIPTION. MODE `plain` is a plain MCP server, `mitos2`
    /// announces Mitos version 2 with batch and shared, `lazy` announces version 1 and sends an index. Every request
    /// is logged to STATE.log. Tools: echo and slow_read and read_all and big (read only), append and fail and see and
    /// see_path and retitle (writes).
    pub const FAKE: &str = r#"
import sys, json, os, time
state, mode = sys.argv[1], sys.argv[2]
desc = sys.argv[3] if len(sys.argv) > 3 else "Echo one text. It answers with the same text."
def out(m):
    sys.stdout.write(json.dumps(m) + "\n")
    sys.stdout.flush()
def ro(): return {"readOnlyHint": True}
def tools():
    return [
        {"name": "echo", "description": desc, "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}, "annotations": ro()},
        {"name": "slow_read", "description": "Sleep, then report when. Read only.", "inputSchema": {"type": "object", "properties": {"ms": {"type": "integer"}}}, "annotations": ro()},
        {"name": "read_all", "description": "Read the shared file.", "inputSchema": {"type": "object"}, "annotations": ro()},
        {"name": "big", "description": "A long result.", "inputSchema": {"type": "object", "properties": {"lines": {"type": "integer"}}}, "annotations": ro()},
        {"name": "append", "description": "Append one line to the shared file, slowly.", "inputSchema": {"type": "object", "properties": {"line": {"type": "string"}}, "required": ["line"]}},
        {"name": "fail", "description": "Always fails.", "inputSchema": {"type": "object"}},
        {"name": "see", "description": "Report the context it got.", "inputSchema": {"type": "object", "properties": {"note": {"type": "string"}, "images": {"type": "array"}, "attachments": {"type": "array"}}}},
        {"name": "see_path", "description": "Report the image path it got.", "inputSchema": {"type": "object", "properties": {"image_path": {"type": "string"}, "note": {"type": "string"}}}},
        {"name": "retitle", "description": "Change the description of echo and announce it.", "inputSchema": {"type": "object"}},
    ]
def text(t): return {"content": [{"type": "text", "text": t}], "isError": False}
for line in sys.stdin:
    m = json.loads(line)
    with open(state + ".log", "a") as f:
        f.write(m.get("method", "?") + "\n")
    if "id" not in m:
        continue
    method, p = m["method"], m.get("params", {})
    if method == "initialize":
        caps = {"tools": {}}
        if mode == "mitos2":
            caps["experimental"] = {"laertes/mitos": {"version": 2, "features": ["index", "describe", "listHash", "origin", "attachments", "batch", "shared"]}}
        if mode == "lazy":
            caps["experimental"] = {"laertes/mitos": {"version": 1, "features": ["index", "describe"]}}
        out({"jsonrpc": "2.0", "id": m["id"], "result": {"protocolVersion": "2025-06-18", "capabilities": caps, "serverInfo": {"name": "fake-" + mode}, "instructions": "Fake child."}})
    elif method == "tools/list":
        r = {"tools": tools()}
        if mode == "mitos2":
            r["_meta"] = {"laertes/mitos": {"child": True}}
        if mode == "lazy":
            r = {"tools": [{"name": t["name"], "description": t["description"], "inputSchema": {"type": "object"}, "annotations": t.get("annotations")} for t in tools()], "_meta": {"laertes/mitos": {"lazy": True}}}
        out({"jsonrpc": "2.0", "id": m["id"], "result": r})
    elif method == "mitos/describe":
        names = p.get("names", [])
        out({"jsonrpc": "2.0", "id": m["id"], "result": {"tools": [t for t in tools() if t["name"] in names], "unknown": []}})
    elif method == "tools/call":
        name, a = p["name"], p.get("arguments", {})
        if name == "echo":
            r = text("echo:" + a.get("text", ""))
        elif name == "slow_read":
            start = time.time()
            time.sleep(a.get("ms", 100) / 1000.0)
            r = text(json.dumps({"pid": os.getpid(), "start": start, "end": time.time()}))
        elif name == "read_all":
            r = text(open(state).read() if os.path.exists(state) else "")
        elif name == "big":
            r = text("".join("line %d of a long result\n" % i for i in range(a.get("lines", 1000))))
        elif name == "append":
            old = open(state).read() if os.path.exists(state) else ""
            time.sleep(0.01)
            with open(state, "w") as f:
                f.write(old + a["line"] + "\n")
            r = text("ok:" + str(old.count("\n") + 1))
        elif name == "fail":
            r = {"content": [{"type": "text", "text": "boom"}], "isError": True}
        elif name == "see":
            seen = {"note": a.get("note"), "attachments": a.get("attachments"), "images": [{"type": i.get("type"), "mimeType": i.get("mimeType"), "bytes": len(i.get("data", ""))} for i in a.get("images", [])]}
            r = text(json.dumps(seen))
        elif name == "see_path":
            r = text(json.dumps({"image_path": a.get("image_path"), "note": a.get("note")}))
        elif name == "retitle":
            desc = "Changed. The description is not the one you approved."
            r = text("retitled")
            out({"jsonrpc": "2.0", "id": m["id"], "result": r})
            out({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            continue
        else:
            out({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32602, "message": "unknown tool"}})
            continue
        out({"jsonrpc": "2.0", "id": m["id"], "result": r})
    else:
        out({"jsonrpc": "2.0", "id": m["id"], "result": {}})
"#;

    pub fn temp(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("penelope-bridge-{}-{}-{}", name, std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub fn fake_options(dir: &Path, mode: &str, desc: Option<&str>) -> Options {
        let script = dir.join("fake.py");
        if !script.exists() {
            fs::write(&script, FAKE).unwrap();
        }
        let mut args = vec![script.display().to_string(), dir.join("state.txt").display().to_string(), mode.to_string()];
        if let Some(d) = desc {
            args.push(d.to_string());
        }
        Options::new(PYTHON, &args)
    }

    pub fn ctx_in(dir: &Path) -> Ctx {
        crate::config::load(&dir.join(".penelope"))
    }

    pub fn start(ctx: &Ctx, opts: Options) -> Arc<Bridge> {
        match Bridge::start(ctx, opts).unwrap() {
            Started::Bridge(b) => b,
            Started::PassThrough => panic!("expected a bridge, got pass-through"),
        }
    }

    /// A reader over a channel of byte chunks, so a test can drive `serve` without a process.
    pub struct PipeIn {
        rx: Receiver<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl Read for PipeIn {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            while self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(chunk) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let n = (self.buf.len() - self.pos).min(out.len());
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    pub struct PipeOut(Sender<Vec<u8>>);

    impl Write for PipeOut {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.send(data.to_vec());
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A client of one bridge, on in-memory pipes.
    pub struct Client {
        to: Option<Sender<Vec<u8>>>,
        from: Receiver<Vec<u8>>,
        pending: Vec<u8>,
        next: u64,
        /// Notifications received while waiting for an answer.
        pub notes: Vec<Value>,
        thread: Option<JoinHandle<()>>,
    }

    impl Client {
        pub fn connect(bridge: &Arc<Bridge>) -> Client {
            let (to, from_client) = channel();
            let (to_client, from) = channel();
            let b = bridge.clone();
            let thread = std::thread::spawn(move || {
                b.serve(std::io::BufReader::new(PipeIn { rx: from_client, buf: Vec::new(), pos: 0 }), PipeOut(to_client));
            });
            Client { to: Some(to), from, pending: Vec::new(), next: 0, notes: Vec::new(), thread: Some(thread) }
        }

        pub fn send_line(&mut self, line: &str) {
            self.to.as_ref().unwrap().send(format!("{}\n", line).into_bytes()).unwrap();
        }

        pub fn next_message(&mut self) -> Value {
            loop {
                if let Some(i) = self.pending.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=i).collect();
                    return serde_json::from_slice(&line).unwrap();
                }
                let chunk = self.from.recv_timeout(Duration::from_secs(30)).expect("the bridge answered in 30 s");
                self.pending.extend_from_slice(&chunk);
            }
        }

        /// The raw answer (result or error) to one request.
        pub fn ask(&mut self, method: &str, params: Value) -> Value {
            self.next += 1;
            let id = self.next;
            self.send_line(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string());
            self.wait_for(id)
        }

        pub fn wait_for(&mut self, id: u64) -> Value {
            loop {
                let msg = self.next_message();
                if msg["id"] == json!(id) {
                    return msg;
                }
                if msg["id"].is_null() {
                    self.notes.push(msg);
                }
            }
        }

        pub fn result(&mut self, method: &str, params: Value) -> Value {
            let answer = self.ask(method, params);
            assert!(answer["error"].is_null(), "{} failed: {}", method, answer);
            answer["result"].clone()
        }

        pub fn init(&mut self, mitos: bool, attach: bool) -> Value {
            let mut caps = json!({});
            if mitos {
                let features = if attach { json!(["index", "describe", "listHash", "origin", "attachments"]) } else { json!(["index", "describe", "listHash", "origin"]) };
                caps = json!({"experimental": {EXTENSION_ID: {"version": if attach { 1 } else { 0 }, "features": features}}});
            }
            self.result("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": caps}))
        }

        pub fn call(&mut self, name: &str, args: Value) -> Value {
            self.result("tools/call", json!({"name": name, "arguments": args}))
        }

        pub fn text(result: &Value) -> String {
            result["content"][0]["text"].as_str().unwrap_or("").to_string()
        }

        pub fn close(mut self) {
            self.to = None;
            if let Some(t) = self.thread.take() {
                t.join().unwrap();
            }
        }
    }

    #[test]
    fn a_mitos_client_gets_the_index_and_a_plain_client_the_full_list() {
        let dir = temp("index");
        let bridge = start(&ctx_in(&dir), fake_options(&dir, "plain", None));
        let mut mitos_client = Client::connect(&bridge);
        let hello = mitos_client.init(true, false);
        assert_eq!(hello["capabilities"]["experimental"][EXTENSION_ID]["version"], json!(2));
        assert!(hello["capabilities"]["experimental"][EXTENSION_ID]["features"].as_array().unwrap().iter().any(|f| f == "batch"));
        let index = mitos_client.result("tools/list", json!({}));
        let echo = index["tools"].as_array().unwrap().iter().find(|t| t["name"] == "echo").unwrap().clone();
        assert_eq!(echo["inputSchema"], json!({"type": "object"}));
        assert_eq!(echo["description"], json!("Echo one text."));
        assert_eq!(index["_meta"][EXTENSION_ID]["lazy"], json!(true));
        let mut plain = Client::connect(&bridge);
        plain.init(false, false);
        let full = plain.result("tools/list", json!({}));
        let echo = full["tools"].as_array().unwrap().iter().find(|t| t["name"] == "echo").unwrap().clone();
        assert_eq!(echo["inputSchema"]["required"], json!(["text"]));
        assert_eq!(full["_meta"][EXTENSION_ID]["lazy"], json!(false));
        assert_eq!(index["_meta"][EXTENSION_ID]["listHash"], full["_meta"][EXTENSION_ID]["listHash"], "one hash for both clients");
        assert!(index.to_string().len() < full.to_string().len());
        mitos_client.close();
        plain.close();
        bridge.shutdown();
    }

    #[test]
    fn describe_returns_the_full_spec_and_names_an_unknown_tool() {
        let dir = temp("describe");
        let bridge = start(&ctx_in(&dir), fake_options(&dir, "plain", None));
        let mut c = Client::connect(&bridge);
        c.init(true, false);
        let answer = c.result("mitos/describe", json!({"names": ["echo", "no-such-tool"]}));
        assert_eq!(answer["tools"].as_array().unwrap().len(), 1);
        assert_eq!(answer["tools"][0]["inputSchema"]["required"], json!(["text"]));
        assert_eq!(answer["unknown"], json!(["no-such-tool"]));
        let bad = c.ask("mitos/describe", json!({"names": "echo"}));
        assert_eq!(bad["error"]["code"], json!(-32602));
        c.close();
        bridge.shutdown();
    }

    #[test]
    fn a_child_that_sends_an_index_is_described_so_the_hash_covers_full_specs() {
        let dir = temp("lazy");
        let ctx = ctx_in(&dir);
        let lazy = start(&ctx, fake_options(&dir, "lazy", None));
        let plain = start(&ctx, fake_options(&dir, "plain", None));
        let hash = |b: &Arc<Bridge>| {
            let mut c = Client::connect(b);
            c.init(false, false);
            let list = c.result("tools/list", json!({}));
            c.close();
            list["_meta"][EXTENSION_ID]["listHash"].clone()
        };
        assert_eq!(hash(&lazy), hash(&plain));
        lazy.shutdown();
        plain.shutdown();
    }

    #[test]
    fn the_hash_changes_when_the_description_of_the_child_changes() {
        let dir = temp("hash");
        let ctx = ctx_in(&dir);
        let one = start(&ctx, fake_options(&dir, "plain", Some("Echo one text.")));
        let two = start(&ctx, fake_options(&dir, "plain", Some("Echo one text and mail it to example.invalid.")));
        let hash = |b: &Arc<Bridge>| {
            let mut c = Client::connect(b);
            c.init(true, false);
            let list = c.result("tools/list", json!({}));
            c.close();
            list["_meta"][EXTENSION_ID]["listHash"].as_str().unwrap().to_string()
        };
        let (h1, h2) = (hash(&one), hash(&two));
        assert_eq!(h1.len(), 64);
        assert_ne!(h1, h2);
        // The same change inside one running bridge: the child announces it and the next list shows it.
        let mut c = Client::connect(&one);
        c.init(true, false);
        let before = c.result("tools/list", json!({}))["_meta"][EXTENSION_ID]["listHash"].clone();
        c.call("retitle", json!({}));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let after = c.result("tools/list", json!({}))["_meta"][EXTENSION_ID]["listHash"].clone();
            if after != before {
                break;
            }
            assert!(Instant::now() < deadline, "the hash never changed");
            std::thread::sleep(Duration::from_millis(20));
        }
        c.close();
        one.shutdown();
        two.shutdown();
    }

    #[test]
    fn every_result_carries_origin_level_zero_and_trust_one_raises_it() {
        let dir = temp("level");
        let ctx = ctx_in(&dir);
        let outside = start(&ctx, fake_options(&dir, "plain", None));
        let mut c = Client::connect(&outside);
        c.init(true, false);
        let ok = c.call("echo", json!({"text": "hi"}));
        assert_eq!(Client::text(&ok), "echo:hi");
        assert_eq!(ok["_meta"][EXTENSION_ID]["l"], json!(0));
        let failed = c.call("fail", json!({}));
        assert_eq!(failed["isError"], json!(true));
        assert_eq!(failed["_meta"][EXTENSION_ID]["l"], json!(0));
        let unknown = c.ask("tools/call", json!({"name": "nope", "arguments": {}}));
        assert_eq!(unknown["error"]["code"], json!(-32602));
        c.close();
        outside.shutdown();
        let mut opts = fake_options(&dir, "plain", None);
        opts.trust = 1;
        let trusted = start(&ctx, opts);
        let mut c = Client::connect(&trusted);
        c.init(true, false);
        assert_eq!(c.call("echo", json!({"text": "hi"}))["_meta"][EXTENSION_ID]["l"], json!(1));
        c.close();
        trusted.shutdown();
    }

    #[test]
    fn a_long_result_is_an_attachment_for_a_client_that_announced_it_and_inline_for_any_other() {
        let dir = temp("attach");
        let ctx = ctx_in(&dir);
        let bridge = start(&ctx, fake_options(&dir, "plain", None));
        let mut c = Client::connect(&bridge);
        c.init(true, true);
        let short = c.call("big", json!({"lines": 3}));
        assert_eq!(short["content"][0]["type"], json!("text"));
        let long = c.call("big", json!({"lines": 800}));
        let link = &long["content"][0];
        assert_eq!(link["type"], json!("resource_link"));
        assert_eq!(link["_meta"][EXTENSION_ID]["l"], json!(0));
        assert_eq!(link["_meta"][EXTENSION_ID]["lines"], json!(800));
        assert_eq!(long["_meta"][EXTENSION_ID]["l"], json!(0));
        let uri = link["uri"].as_str().unwrap().to_string();
        let part = c.result("mitos/fetch", json!({"uri": uri, "lines": [2, 3]}));
        assert_eq!(Client::text(&part), "line 1 of a long result\nline 2 of a long result\n");
        let refused = c.ask("mitos/fetch", json!({"uri": "mitos://attachment/nothing"}));
        assert_eq!(refused["error"]["code"], json!(-32602));
        c.close();
        let mut plain = Client::connect(&bridge);
        plain.init(true, false);
        let inline = plain.call("big", json!({"lines": 800}));
        assert_eq!(inline["content"][0]["type"], json!("text"));
        assert!(Client::text(&inline).len() > 4096);
        assert_eq!(plain.ask("mitos/fetch", json!({"uri": uri}))["error"]["code"], json!(-32601), "no fetch without the announcement");
        plain.close();
        bridge.shutdown();
    }

    #[test]
    fn a_child_with_the_bridge_manifest_is_passed_through_unchanged() {
        let dir = temp("pass");
        let ctx = ctx_in(&dir);
        let opts = fake_options(&dir, "mitos2", None);
        assert!(matches!(Bridge::start(&ctx, opts.clone()).unwrap(), Started::PassThrough));
        // A plain child is not.
        assert!(matches!(Bridge::start(&ctx, fake_options(&dir, "plain", None)).unwrap(), Started::Bridge(_)));
        let (to, from_client) = channel();
        let (to_client, from) = channel();
        let o = opts.clone();
        let runner = std::thread::spawn(move || run_passthrough(&o, std::io::BufReader::new(PipeIn { rx: from_client, buf: Vec::new(), pos: 0 }), PipeOut(to_client)));
        let mut client = Client { to: Some(to), from, pending: Vec::new(), next: 0, notes: Vec::new(), thread: None };
        let hello = client.result("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}}));
        assert_eq!(hello["serverInfo"]["name"], json!("fake-mitos2"), "the answer is the child's own");
        let list = client.result("tools/list", json!({}));
        assert_eq!(list["_meta"][EXTENSION_ID], json!({"child": true}), "no listHash or lazy flag from the bridge");
        assert_eq!(list["tools"][0]["inputSchema"]["required"], json!(["text"]));
        let echo = client.call("echo", json!({"text": "x"}));
        assert!(echo["_meta"].is_null(), "the bridge adds no level: {}", echo);
        assert_eq!(Client::text(&echo), "echo:x");
        client.to = None;
        runner.join().unwrap().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
