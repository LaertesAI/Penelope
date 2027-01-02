//! The official `claude` command as a long-lived child: one process per session that talks stream-json over
//! stdin and stdout, the protocol the Claude Agent SDKs speak (`--input-format stream-json --output-format stream-json
//! --verbose`). A user message goes in as one JSON line, `system`, `assistant`, `user`, `stream_event` and finally
//! `result` lines come out. Penelope never opens, copies or refreshes the credential files of the claude command;
//! the child logs in by itself. Config `claude.transport`: `sdk-stream` (default) or `per-turn` (one process per turn).

use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};

/// The variables that would bill an API key instead of the Claude subscription. They stay out of the child unless the
/// person chose API-key mode (config `claude.api_key_mode`: true).
const KEY_VARS: [&str; 2] = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"];

static API_KEY_MODE: AtomicBool = AtomicBool::new(false);
static USER_SETTINGS: AtomicBool = AtomicBool::new(false);
static COMMAND: std::sync::RwLock<String> = std::sync::RwLock::new(String::new());

/// Reads the switches of config `claude` into the process: callers that hold no config (the weaker model, a scout, an
/// agent step) spawn the command with the same settings. Called after the config is loaded and before each claude turn.
pub fn configure(cfg: &Value) {
    API_KEY_MODE.store(cfg["claude"]["api_key_mode"].as_bool().unwrap_or(false), Ordering::SeqCst);
    USER_SETTINGS.store(cfg["claude"]["user_settings"].as_bool().unwrap_or(false), Ordering::SeqCst);
    if let Ok(mut c) = COMMAND.write() {
        *c = cfg["claude"]["command"].as_str().unwrap_or("").trim().to_string();
    }
}

pub fn api_key_mode() -> bool {
    API_KEY_MODE.load(Ordering::SeqCst)
}

/// True for the long-lived transport. Anything but `per-turn` means `sdk-stream`.
pub fn streaming(cfg: &Value) -> bool {
    let env = std::env::var("PENELOPE_CLAUDE_TRANSPORT").ok();
    env.as_deref().or_else(|| cfg["claude"]["transport"].as_str()).unwrap_or("sdk-stream") != "per-turn"
}

/// Flags that keep the child away from the Claude Code setup of the person: the user settings (hooks of other tools
/// that run at the start and the end of every turn, enabled plugins) and the skills and commands of that setup, which
/// Penelope offers by itself. Project and local settings still load. Config `claude.user_settings: true` loads all.
/// The flag that carries Penelope's rules. They replace the prompt of the claude program, which describes tools that are
/// switched off here (6,500 tokens per session). With `claude.user_settings` the program keeps its own prompt in front.
pub fn system_flag() -> &'static str {
    if USER_SETTINGS.load(Ordering::SeqCst) { "--append-system-prompt" } else { "--system-prompt" }
}

pub fn isolation_flags(cfg: &Value) -> Vec<String> {
    if cfg["claude"]["user_settings"].as_bool().unwrap_or_else(|| USER_SETTINGS.load(Ordering::SeqCst)) {
        return Vec::new();
    }
    vec!["--setting-sources".into(), "project,local".into(), "--disable-slash-commands".into()]
}

/// A command for the claude executable with the key variables removed (unless the person chose API-key mode).
pub fn command(cfg: &Value) -> Command {
    let program = match cfg["claude"]["command"].as_str().filter(|c| !c.trim().is_empty()) {
        Some(c) => c.to_string(),
        None => COMMAND.read().map(|c| c.clone()).ok().filter(|c| !c.is_empty()).unwrap_or_else(|| "claude".to_string()),
    };
    let mut cmd = Command::new(program);
    scrub(&mut cmd);
    crate::governor::mark_child(&mut cmd);
    cmd
}

/// The one way to start `claude -p` for a turn, a scout, an agent step or the weaker model: the key variables removed
/// and the isolation flags set. `cfg` may be `Value::Null`; the process-wide settings of `configure` apply then.
pub fn print_command(cfg: &Value) -> Command {
    let mut cmd = command(cfg);
    cmd.args(isolation_flags(cfg));
    if cfg["_one_shot"].as_bool() == Some(true) {
        keep_for_minutes(&mut cmd);
    }
    cmd
}

/// A run that nobody comes back to: `penelope ask`, a scout, an agent step. The claude command keeps its cache for an hour
/// and pays twice the input price for every write; five minutes cost 1.25 times. A chat keeps the hour, because the
/// person often answers later than five minutes. A choice in the person's environment stays.
pub fn keep_for_minutes(cmd: &mut Command) {
    if ["ENABLE_PROMPT_CACHING_1H", "FORCE_PROMPT_CACHING_5M"].iter().all(|v| std::env::var_os(v).is_none()) {
        cmd.env("FORCE_PROMPT_CACHING_5M", "1");
    }
}

/// 128 random bits as hex, from the keys the standard library seeds per process and the clock. For a secret that two
/// processes of one Penelope share through their environment.
pub fn nonce() -> String {
    use std::hash::BuildHasher;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let part = |salt: u64| {
        std::collections::hash_map::RandomState::new().hash_one((now, std::process::id(), salt))
    };
    format!("{:016x}{:016x}", part(1), part(2))
}

/// Removes the variables that would switch the child to API-key billing.
pub fn scrub(cmd: &mut Command) {
    if !api_key_mode() {
        for var in KEY_VARS {
            cmd.env_remove(var);
        }
    }
    cmd.env_remove("CLAUDECODE");
    // The claude command asks a model for a summary of the end of every turn and holds the result back until it
    // arrives (about 2 seconds). Penelope does not show it, so the cheap local rule does the job.
    if std::env::var_os("CLAUDE_CODE_CLASSIFIER_SUMMARY").is_none() {
        cmd.env("CLAUDE_CODE_CLASSIFIER_SUMMARY", "0");
    }
    // Penelope brings its own rules, memory and git notes. The program's own copies cost 9,000 tokens per session.
    if !USER_SETTINGS.load(Ordering::SeqCst) {
        for var in ["CLAUDE_CODE_DISABLE_AUTO_MEMORY", "CLAUDE_CODE_DISABLE_CLAUDE_MDS", "CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS"] {
            cmd.env(var, "1");
        }
    }           // a child of Penelope is no child of a Claude Code session
}

/// A stable fingerprint of what the child was started with. A different one means a new process.
pub fn fingerprint(parts: &[String]) -> u64 {
    let mut h = DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

/// What `Stream::recv` found.
pub enum Next {
    Line(Value),
    /// The process closed its output: it ended or crashed.
    Closed,
    /// Nothing came for the whole idle time.
    TimedOut,
}

pub struct Stream {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    pub key: u64,
    /// The file the MCP server reads the gates state from, removed with the process.
    pub live: Option<std::path::PathBuf>,
    /// The secret that signs the live file. Only this process and its MCP server know it.
    pub nonce: String,
}

impl Stream {
    /// Starts the process in its own process group. `args` come without the program name and must not hold `-p`.
    pub fn spawn(cfg: &Value, args: &[String], key: u64, live: Option<std::path::PathBuf>, nonce: String) -> Result<Stream, String> {
        let mut cmd = print_command(cfg);
        cmd.args(["--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--include-partial-messages"]);
        cmd.args(args);
        Stream::start(cmd, key, live, nonce)
    }

    fn start(mut cmd: Command, key: u64, live: Option<std::path::PathBuf>, nonce: String) -> Result<Stream, String> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);                 // the MCP servers of the process share the group and leave with it
            cmd.env(OWNER_ENV, std::process::id().to_string());
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
            .map_err(|e| format!("cannot start the claude command: {}. Install Claude Code or switch to an API key with 'penelope setup' or '/providers'.", e))?;
        let stdin = child.stdin.take();
        let out = child.stdout.take().ok_or("the claude command has no output")?;
        let err = child.stderr.take();
        let (tx, rx) = channel();
        if let Some(err) = err {
            let tx_err = tx.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(err).lines() {
                    let Ok(line) = line else { break };
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && tx_err.send(json!({"type": "stderr", "text": trimmed})).is_err() {
                        break;
                    }
                }
            });
        }
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                let v = serde_json::from_str::<Value>(line.trim()).unwrap_or_else(|_| json!({"type": "raw", "text": line}));
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        Ok(Stream { child, stdin, rx, key, live, nonce })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// One user message, in the shape the Agent SDKs write.
    pub fn send_user(&mut self, text: &str) -> Result<(), String> {
        self.send_line(&json!({"type": "user", "message": {"role": "user", "content": text}, "parent_tool_use_id": null, "session_id": "default"}))
    }

    fn send_line(&mut self, line: &Value) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("the claude command has no input")?;
        writeln!(stdin, "{}", line).and_then(|_| stdin.flush()).map_err(|e| format!("cannot write to the claude command: {}", e))
    }

    /// Throws away every line the process wrote since the last turn ended (a late summary, a status line, a result of a
    /// background task). A line that arrives after the next message was sent is told apart by the caller.
    pub fn drain_stale(&mut self) -> usize {
        let mut n = 0;
        while self.rx.try_recv().is_ok() {
            n += 1;
        }
        n
    }

    pub fn recv(&mut self, idle: Duration) -> Next {
        match self.rx.recv_timeout(idle) {
            Ok(v) => Next::Line(v),
            Err(RecvTimeoutError::Timeout) => Next::TimedOut,
            Err(RecvTimeoutError::Disconnected) => Next::Closed,
        }
    }

    /// True while the process runs.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

/// The models the claude command offers to its login, as it reports them: `value` (an alias or a full name),
/// `resolvedModel`, `displayName`. The answer to the `initialize` request comes from the program itself, so no model is
/// called and nothing is billed. Settings, hooks, skills and MCP servers stay out and the process ends right after. The
/// same answer names the account; that part is dropped here.
pub fn list_models(cfg: &Value, wait: Duration) -> Result<Vec<Value>, String> {
    let mut cmd = command(cfg);
    cmd.args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--setting-sources", "", "--strict-mcp-config", "--disable-slash-commands"]);
    cmd.current_dir(std::env::temp_dir());                 // no project file of the current folder is read
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);                   // CREATE_NO_WINDOW: the window asks for this list by itself
    }
    let mut stream = Stream::start(cmd, 0, None, String::new())?;
    stream.send_line(&json!({"type": "control_request", "request_id": "models", "request": {"subtype": "initialize"}}))?;
    let end = std::time::Instant::now() + wait;
    let mut said = String::new();
    loop {
        match stream.recv(end.saturating_duration_since(std::time::Instant::now())) {
            Next::Line(v) if v["type"] == "control_response" && v["response"]["request_id"] == "models" => {
                return match v["response"]["response"]["models"].as_array() {
                    Some(list) if !list.is_empty() => Ok(list.clone()),
                    _ => Err(v["response"]["error"].as_str().map(|e| format!("the claude command answered: {}", e))
                        .unwrap_or_else(|| "this version of the claude command reports no models".to_string())),
                };
            }
            Next::Line(v) => if v["type"] == "stderr" { said = v["text"].as_str().unwrap_or("").chars().take(200).collect(); },
            Next::Closed => return Err(if said.is_empty() { "the claude command ended without a model list".to_string() } else { format!("the claude command ended: {}", said) }),
            Next::TimedOut => return Err(format!("the claude command sent no model list within {} s", wait.as_secs())),
        }
    }
}

/// The process that reads the answers. Its MCP server ends the group when that process is gone (`mcp::serve`): a killed
/// window would otherwise leave a claude command that works and spends for nobody.
pub const OWNER_ENV: &str = "PENELOPE_OWNER_PID";

/// Run by the MCP server: ends the group it shares with its claude command once the owner is gone.
pub fn watch_owner(ctx: &crate::config::Ctx) {
    let Some(owner) = std::env::var(OWNER_ENV).ok().and_then(|p| p.trim().parse::<u64>().ok()) else { return };
    std::env::remove_var(OWNER_ENV);             // the claude commands this server starts have an owner of their own
    if !crate::platform::process_alive(owner, "penelope") { return; }
    let ctx = ctx.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        if !crate::platform::process_alive(owner, "penelope") {
            // A command of the run tool has a process group of its own: its watcher ends it within half a second.
            crate::tools::OWNER_GONE.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(500));
            crate::agentlive::close_unfinished(&ctx, true);            // the subagents of this server end with it
            #[cfg(unix)]
            { let _ = Command::new("kill").args(["-TERM", "0"]).stdout(Stdio::null()).stderr(Stdio::null()).status(); }
            std::process::exit(0);
        }
    });
}

/// Ends a whole process group: the claude command and the MCP servers it started.
fn kill_group(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", pid)]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    #[cfg(not(unix))]
    {
        crate::platform::kill_tree(pid as u64);
    }
}

impl Drop for Stream {
    /// Closing the input lets the process and its servers leave on their own; after about 2 seconds the group is killed.
    fn drop(&mut self) {
        drop(self.stdin.take());
        let pid = self.child.id();
        for _ in 0..10 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        kill_group(pid);                            // also what an exited leader left behind
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(path) = &self.live {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The context after the last step and the cache reads of a whole session, from the file the claude command keeps of it.
/// Only the token counts are read. None when it keeps none.
pub fn stored_usage(session: &str) -> Option<(u64, u64)> {
    let base = std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|d| !d.trim().is_empty()).map(std::path::PathBuf::from)
        .unwrap_or_else(|| crate::platform::home().join(".claude"));
    stored_usage_in(&base, session)
}

fn stored_usage_in(base: &std::path::Path, session: &str) -> Option<(u64, u64)> {
    if session.is_empty() || !session.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    let name = format!("{}.jsonl", session);
    let path = std::fs::read_dir(base.join("projects")).ok()?.flatten().map(|d| d.path().join(&name)).find(|p| p.is_file())?;
    let (mut context, mut cached, mut seen) = (0, 0, std::collections::HashSet::new());
    for line in BufReader::new(std::fs::File::open(path).ok()?).lines().map_while(Result::ok) {
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        if v["type"] != "assistant" || v["isSidechain"] == true {
            continue;
        }
        let usage = &v["message"]["usage"];
        let step = crate::autoroute::step_context(usage);
        if step > 0 {
            context = step;
        }
        // One message comes once per content block, each time with the same usage.
        if seen.insert(v["message"]["id"].as_str().unwrap_or("").to_string()) {
            cached += usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
        }
    }
    (context > 0).then_some((context, cached))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_nobody_comes_back_to_keeps_its_cache_for_minutes_and_a_chat_for_an_hour() {
        let short = |cfg: Value| print_command(&cfg).get_envs().any(|(k, v)| k == "FORCE_PROMPT_CACHING_5M" && v.is_some());
        let chosen = ["ENABLE_PROMPT_CACHING_1H", "FORCE_PROMPT_CACHING_5M"].iter().any(|v| std::env::var_os(v).is_some());
        assert_eq!(short(json!({"_one_shot": true})), !chosen);
        assert!(!short(json!({})) && !short(Value::Null), "a chat keeps the hour");
    }

    #[test]
    fn the_key_variables_are_removed_from_the_child() {
        let mut cmd = Command::new("true");
        scrub(&mut cmd);
        let removed: Vec<String> = cmd.get_envs().filter(|(_, v)| v.is_none()).map(|(k, _)| k.to_string_lossy().to_string()).collect();
        assert!(removed.contains(&"ANTHROPIC_API_KEY".to_string()) && removed.contains(&"ANTHROPIC_AUTH_TOKEN".to_string()), "{:?}", removed);
    }

    #[test]
    fn the_transport_is_a_stream_unless_per_turn_is_set() {
        assert!(streaming(&json!({})) && streaming(&json!({"claude": {"transport": "sdk-stream"}})));
        assert!(!streaming(&json!({"claude": {"transport": "per-turn"}})));
    }

    #[test]
    fn a_changed_part_changes_the_fingerprint() {
        let a = fingerprint(&["--model".into(), "sonnet".into()]);
        assert_eq!(a, fingerprint(&["--model".into(), "sonnet".into()]));
        assert_ne!(a, fingerprint(&["--model".into(), "haiku".into()]));
    }

    #[test]
    fn every_way_to_start_claude_removes_the_key_variables() {
        // the helper that agents, scouts, the weaker model and the turns use
        let cmd = print_command(&Value::Null);
        let removed: Vec<String> = cmd.get_envs().filter(|(_, v)| v.is_none()).map(|(k, _)| k.to_string_lossy().to_string()).collect();
        assert!(removed.contains(&"ANTHROPIC_API_KEY".to_string()) && removed.contains(&"ANTHROPIC_AUTH_TOKEN".to_string()));
        assert!(cmd.get_args().any(|a| a == "--setting-sources"));
        // no other file starts the command by hand
        for (name, text) in [("agents.rs", include_str!("agents.rs")), ("scout.rs", include_str!("scout.rs")), ("weak.rs", include_str!("weak.rs")), ("backend.rs", include_str!("backend.rs")), ("clusters.rs", include_str!("clusters.rs"))] {
            let code = text.split("#[cfg(test)]").next().unwrap();
            assert!(!code.contains("Command::new(\"claude\")"), "{} starts claude without the helper", name);
        }
    }

    #[test]
    fn the_stored_usage_of_a_session_is_its_last_step_and_each_cache_read_once() {
        let base = std::env::temp_dir().join(format!("penelope-claude-usage-{}", std::process::id()));
        let dir = base.join("projects").join("-home-x");
        std::fs::create_dir_all(&dir).unwrap();
        let step = |id: &str, side: bool, input: u64, read: u64| json!({"type": "assistant", "isSidechain": side, "message": {"id": id, "usage": {"input_tokens": input, "cache_read_input_tokens": read, "cache_creation_input_tokens": 10}}}).to_string();
        let lines = [json!({"type": "user", "message": {"content": "the \"usage\" of x"}}).to_string(), step("a", false, 5, 100), step("a", false, 5, 100), step("s", true, 9, 9000), "{broken \"usage\"".to_string(), step("b", false, 7, 200)];
        std::fs::write(dir.join("abc-1.jsonl"), lines.join("\n")).unwrap();
        assert_eq!(stored_usage_in(&base, "abc-1"), Some((217, 300)));
        assert_eq!(stored_usage_in(&base, "abc-2"), None);
        assert_eq!(stored_usage_in(&base, "../-home-x/abc-1"), None);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_nonce_differs_each_time() {
        assert_ne!(nonce(), nonce());
        assert_eq!(nonce().len(), 32);
    }

    #[cfg(unix)]
    #[test]
    fn no_child_of_the_process_survives_the_stream() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("penelope-group-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("claude");
        std::fs::write(&script, "#!/bin/sh\nsleep 300 &\necho $! > \"$(dirname \"$0\")/child.pid\"\nsleep 300\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = json!({"claude": {"command": script.to_string_lossy()}});
        let stream = Stream::spawn(&cfg, &[], 1, None, nonce()).unwrap();
        for _ in 0..50 {
            if dir.join("child.pid").exists() { break; }
            std::thread::sleep(Duration::from_millis(50));
        }
        let child: u32 = std::fs::read_to_string(dir.join("child.pid")).unwrap().trim().parse().unwrap();
        let alive = |pid: u32| Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
        assert!(alive(child));
        let leader = stream.pid();
        drop(stream);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!alive(child), "the sleep the process started is gone");
        assert!(!alive(leader));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
