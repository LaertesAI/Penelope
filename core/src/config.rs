//! Where Penelope keeps its files and which models it talks to.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Ctx {
    pub root: PathBuf,
    pub cfg: Value,
}

/// Resolves the project workspace directory from `ctx`.
/// Honors explicit `_project_dir`, avoids `$HOME` when `ctx.root` is `~/.penelope`, and uses
/// `current_dir()` when invoked inside a nested subdirectory beneath an ancestor `.penelope/`.
pub fn workspace_root(ctx: &Ctx) -> PathBuf {
    if let Some(proj) = ctx.cfg["_project_dir"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(proj);
    }
    let cwd = std::env::current_dir().ok();
    let home_root = crate::platform::penelope_home();
    if ctx.root != home_root && ctx.root.file_name().and_then(|s| s.to_str()) == Some(".penelope") {
        if let Some(parent) = ctx.root.parent() {
            if !parent.as_os_str().is_empty() {
                if let Some(ref cur) = cwd {
                    if cur.starts_with(parent) {
                        return cur.clone();
                    }
                }
                return parent.to_path_buf();
            }
        }
    }
    cwd.unwrap_or_else(|| ctx.root.clone())
}

/// What separates the folders of `SDL_MCP_IMAGE_DIRS` and `screencodec.images`: Python's `os.pathsep`, which ScreenCodec
/// splits at. A `:` would cut `C:\pictures` in two on Windows.
const IMAGE_DIRS_SEPARATOR: char = if cfg!(windows) { ';' } else { ':' };

/// The folders ScreenCodec may read pictures from (`SDL_MCP_IMAGE_DIRS`), separated by `IMAGE_DIRS_SEPARATOR`.
/// A configured `screencodec.images` comes first and keeps working; the folders Penelope itself puts pasted
/// attachments in are always appended, so a pasted picture is readable whatever the person configured.
/// Never `/` or `$HOME` by itself. ScreenCodec realpaths the requested file and checks the prefix, so `..`
/// and a symlink out of a folder stay refused.
pub fn image_dirs(ctx: &Ctx) -> String {
    let mut dirs: Vec<String> = Vec::new();
    if let Some(explicit) = ctx.cfg["screencodec"]["images"].as_str() {
        for dir in explicit.split(IMAGE_DIRS_SEPARATOR).map(str::trim).filter(|s| !s.is_empty()) {
            if !dirs.iter().any(|known| known == dir) {
                dirs.push(dir.to_string());
            }
        }
    }
    for dir in [
        ctx.root.join("pasted"),
        ctx.root.join("shots"),
        workspace_root(ctx).join(".penelope").join("pasted"),
        workspace_root(ctx).join(".penelope").join("shots"),
        workspace_root(ctx).join(".scratch"),
        crate::platform::penelope_home().join("pasted"),
        crate::platform::penelope_home().join("shots"),
    ] {
        let dir = dir.display().to_string();
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs.join(&IMAGE_DIRS_SEPARATOR.to_string())
}

pub(crate) fn pasted_dirs(ctx: &Ctx) -> [PathBuf; 2] {
    [ctx.root.join("pasted"), crate::platform::penelope_home().join("pasted")]
}

/// The file a model means: a path that exists (in the project when it is relative), or the name of a pasted file.
pub fn pasted_file(ctx: &Ctx, given: &str) -> Option<PathBuf> {
    let given = given.trim();
    if given.is_empty() { return None; }
    let path = crate::tools::expand_home(given).map(PathBuf::from).unwrap_or_else(|| workspace_root(ctx).join(given));
    if path.is_file() { return Some(path); }
    let name = path.file_name()?;
    pasted_dirs(ctx).into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// The newest pasted files, for the answer to a name that does not exist.
pub fn newest_pasted(ctx: &Ctx, n: usize) -> Vec<String> {
    let mut files: Vec<(std::time::SystemTime, String)> = pasted_dirs(ctx).iter().filter_map(|d| fs::read_dir(d).ok()).flatten().flatten()
        .filter_map(|e| Some((e.metadata().ok().filter(|m| m.is_file())?.modified().ok()?, e.path().display().to_string()))).collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.into_iter().take(n).map(|(_, p)| p).collect()
}

/// Allowed hosts for ScreenCodec (`SDL_MCP_ALLOW_HOSTS`). Always includes local loopback (`localhost`, `127.0.0.1`,
/// `[::1]`) so ScreenCodec can inspect local dev servers and preview pages out of the box, unless explicitly set
/// to `"none"` or `"off"`.
pub fn screen_hosts(ctx: &Ctx) -> String {
    let raw = ctx.cfg["screencodec"]["hosts"].as_str().unwrap_or("").trim();
    if raw.eq_ignore_ascii_case("none") || raw.eq_ignore_ascii_case("off") {
        return String::new();
    }
    let mut hosts: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    for local in ["localhost", "127.0.0.1", "[::1]"] {
        if !hosts.iter().any(|h| h.eq_ignore_ascii_case(local)) {
            hosts.push(local.to_string());
        }
    }
    hosts.join(",")
}

pub fn default_config() -> Value {
    json!({
        "main": {"kind": "claude-cli", "model": "sonnet", "effort": "high"},
        "weak": {"kind": "claude-cli", "model": "haiku", "effort": "low"},
        "route": "fixed",
        "route_context_limit": 100000,
        "run_policy": "safe",
        "sandbox": "off",
        "temp": "ssd",
        "edit_policy": "ask",
        "test_command": "",
        "test_attempts": 3,
        "eurykleia": "on",
        "recorder": "off",
        "check": {"mode": "gate", "module_tests": "", "run": "", "candidates": 3, "models": ["weak"], "timeout": 300, "budget": 1200, "nudges": 1},
        "delegate": "auto",
        "tasks": {"max_in_progress": 1, "retries": 2, "stale_secs": 120, "heartbeat_secs": 10, "timeout_secs": 3600, "cluster_stale_secs": 900},
        "search": {"kind": "auto", "url": "", "api_key_env": "BRAVE_API_KEY", "tavily_api_key_env": "TAVILY_API_KEY",
                   "exa_api_key_env": "EXA_API_KEY", "firecrawl_api_key_env": "FIRECRAWL_API_KEY", "fanout": true,
                   "cache": true, "cache_ttl": 3600, "limit": 8, "language": "en", "safe": true,
                   "jina": false, "jina_base": "https://r.jina.ai/", "wikipedia": false,
                   "searxng_url": "", "api_url": "", "server_api_key_env": "PENELOPE_SEARCH_API_KEY", "urls": [],
                   "rerank": {"url": "", "api_key_env": "RERANK_API_KEY", "enabled": false}},
        "limits": {"agents": 0, "builds": 0, "jobs": 0},
        "research": {"max_rounds": 3, "max_parallel": 3, "pages_per_sub": 4, "page_chars": 12000, "max_queries": 3, "max_searches": 3, "max_checks": 80, "default_price": [3.0, 15.0]},
        "reader": {"enabled": true, "url": "", "api_key_env": "PENELOPE_READER_API_KEY"},
        "privacy": "rules",
        "language": "auto",
        "privacy_answers": true,
        "auto_learn": true,
        "auto_skills": true,
        "suggest_builds": true,
        "skills": {"load_without_asking": 0.6, "ask_from": 0.2, "allow_skill_new": false},
        "laertes_server": {"enabled": false, "messages_api_url": crate::cloud::MESSAGES_API_URL},
        "mode": "auto",
        "modes": {"default": "code", "confirm_rights": true,
                  "chat": {"model": "weak", "effort": "low", "route": "fixed"},
                  "work": {"model": "", "effort": "", "route": ""},
                  "agents": {"model": "", "effort": "", "route": ""},
                  "code": {"model": "", "effort": "", "route": "", "edit_policy": "worktree"}},
        "agent_verify": true,
        "workers": {"effort": "high"},
        "roles": {},
        "screencodec": {"command": "", "hosts": "", "images": "", "args": "", "desktop": "ask", "desktop_input": "off", "input_cmd": ""},
        "cursor": {"command": "", "enabled": true},
        "eur_per_usd": 0.92,
        "monthly_budget_eur": 0.0,
        "blob_budget": false,
        "blob_budget_eur": 2.0,
        "session_budget_eur": 0.0,
        "prices": default_prices(),
        "plugin_dirs": null,
        "plugin_home": null,
        "brief": {"hosts": [], "roots": []},
        "mitos": {"attach_over_bytes": 8192, "fetch_cap_bytes": 16384, "store_max_bytes": 524288000},
        "apps": {"allow_install": false, "rights": {"files": false, "network": false, "shell": false}},
        "update": {"url": "", "channel": "stable", "public_key": ""},
        "panel": crate::panel::default_json(),
        "global_memory": null,
        "shared_memory": {"dir": ""},
        "board": {"enabled": false, "ttl_hours": 72, "max_entries": 200, "prompt_lines": 12},
        "clipboard": {"read": "", "write": ""},
        "ask": {"timeout_secs": 900, "clarify": "often", "refine": "auto"},
        "permissions": {},
        "hooks": {},
        "hooks_enabled": true,
        "notify": {"desktop": false, "kinds": ["factory_done", "factory_failed", "cluster_done", "workflow_done", "message"]}
    })
}

/// List prices in dollars per million tokens, input then output. The longest name in a model name wins, so an older
/// family keeps its own price. Anthropic list, read 2026-11-27: https://platform.claude.com/docs/en/about-claude/pricing
/// Haiku 5.5 up to 100K prompt $0.10/$0.50, Sonnet 5.5 $2/$10, Opus 5.5 $4/$20.
pub(crate) fn default_prices() -> Value {
    json!({"opus": [4.0, 20.0], "sonnet": [2.0, 10.0], "haiku": [0.1, 0.5],
           "claude-fable-5-2": [8.0, 40.0], "claude-fable-5": [10.0, 50.0],
           "claude-opus-5-6": [4.0, 20.0], "claude-sonnet-5-6": [2.0, 10.0],
           "claude-sonnet-5-5": [2.0, 10.0], "claude-haiku-5-5": [0.1, 0.5],
           "claude-opus-5-5": [4.0, 20.0], "claude-opus-5": [5.0, 25.0], "claude-opus-4-5": [5.0, 25.0],
           "claude-opus-4-6": [5.0, 25.0], "claude-opus-4-7": [5.0, 25.0], "claude-opus-4-8": [5.0, 25.0],
           "claude-opus-4": [15.0, 75.0],
           "claude-sonnet-5": [2.0, 10.0], "claude-sonnet-4": [3.0, 15.0], "claude-haiku-4": [1.0, 5.0],
           "deepseek-v4.1": [0.15, 0.6], "deepseek-v4.1-flash": [0.15, 0.6],
           "deepseek-chat": [0.27, 1.1], "deepseek-reasoner": [0.55, 2.19], "deepseek-v3": [0.27, 1.1],
           "mimo-v2.6": [0.14, 0.28],
           "glm-5.3": [0.2, 0.8], "qwen3.8": [0.2, 0.6], "kimi-k3": [0.6, 2.5],
           // Read 2026-12-30. dev.meta.ai/docs/pricing-rate-limits:
           "muse-ember-1.1": [0.07, 0.35],
           // Retired on 2026-12-16, no list of Meta names it any more. Third-party figure (LiteLLM price file):
           "muse-spark-1.3-contributor": [0.1, 0.2],
           // alibabacloud.com/help/en/model-studio/qwen4-max (Singapore):
           "qwen4-max": [1.5, 4.5],
           // api-docs.deepseek.com/quick_start/pricing, off-peak. At peak hours the list says 1.32 and 3.96:
           "deepseek-v4-pro": [0.66, 1.98], "deepseek-flash": [0.15, 0.6],
           // docs.z.ai/guides/overview/pricing, platform.minimax.io/docs/pricing/overview:
           "glm-5.4": [1.4, 4.4], "minimax-m3.1-flash": [0.15, 0.6],
           // developers.openai.com/api/docs/pricing, up to 272K input:
           "gpt-6-luna": [0.1, 0.5]})
}

/// The nearest `.penelope` folder upwards from the working directory, else `~/.penelope`.
pub fn find_root(explicit: Option<&str>) -> PathBuf {
    if let Some(p) = explicit {
        return PathBuf::from(p);
    }
    root_from(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")), true)
}

/// The same search from a given folder. With `rename` false an old `.strix` or `.kate` folder is left alone, so a
/// folder switch never changes files on disk.
pub fn root_from(start: &Path, rename: bool) -> PathBuf {
    let mut dir = start.to_path_buf();
    loop {
        if dir.join(".penelope").is_dir() {
            return dir.join(".penelope");
        }
        if rename {
            if let Some(old) = adopt(&dir) {
                return old;
            }
        }
        if !dir.pop() {
            break;
        }
    }
    let home = crate::platform::home();
    if !home.join(".penelope").is_dir() && rename {
        if let Some(old) = adopt(&home) {
            return old;
        }
    }
    home.join(".penelope")
}

/// A folder `.strix` or `.kate` from versions before 0.5.0 becomes `.penelope`. If the rename fails, the old folder stays in use.
fn adopt(dir: &Path) -> Option<PathBuf> {
    for old in [".strix", ".kate"] {
        if dir.join(old).is_dir() {
            return Some(match fs::rename(dir.join(old), dir.join(".penelope")) {
                Ok(()) => dir.join(".penelope"),
                Err(_) => dir.join(old),
            });
        }
    }
    None
}

/// A new project folder starts from the settings in `~/.penelope/config.json` when they exist, so `penelope init`
/// keeps the main model, privacy level and budgets chosen in `penelope setup`. Before, the project got the built-in
/// defaults (main model claude-cli sonnet) and the home settings were ignored in that folder. The file holds names of
/// key variables, never keys. An existing project config is left alone.
pub fn seed_from_home(root: &Path) -> bool {
    seed_from(&crate::platform::penelope_home().join("config.json"), root)
}

fn seed_from(home_config: &Path, root: &Path) -> bool {
    let target = state_dir(root).join("config.json");
    if target.exists() || home_config == target.as_path() {
        return false;
    }
    let Ok(text) = config_text(home_config) else { return false };
    if !serde_json::from_str::<Value>(&text).map(|v| v.is_object()).unwrap_or(false) {
        return false;
    }
    let _ = fs::create_dir_all(target.parent().unwrap_or(root));
    fs::write(&target, text).is_ok()
}

/// The config text an eval put aside while it runs with widened rights.
pub(crate) const EVAL_BACKUP: &str = "config.eval-backup.json";

/// Puts the config back that a killed eval left widened. An eval that still runs keeps its config.
pub(crate) fn undo_dead_eval(root: &Path) {
    let backup = root.join(EVAL_BACKUP);
    let Some(v) = fs::read_to_string(&backup).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { return };
    let pid = v["pid"].as_u64().and_then(|p| u32::try_from(p).ok()).unwrap_or(0);
    if crate::ask::pid_alive(pid) && crate::ask::pid_start(pid) == v["start"].as_u64() {
        return;
    }
    let path = root.join("config.json");
    let done = match v["before"].as_str() { Some(text) => crate::fslock::write_atomic(&path, text.as_bytes()).is_ok(), None => fs::remove_file(&path).is_ok() };
    if done { let _ = fs::remove_file(&backup); }
}

pub fn load(root: &Path) -> Ctx {
    let ctx = load_in(root, &crate::platform::penelope_home());
    NO_QUESTIONS.store(approvals_none(&ctx.cfg), std::sync::atomic::Ordering::Relaxed);
    ctx
}

/// The text of a config file without the byte order mark that Windows editors put in front. A blank file is `{}`.
pub fn config_text(path: &Path) -> std::io::Result<String> {
    let text = fs::read_to_string(path)?;
    let text = text.trim_start_matches('\u{feff}');
    Ok(if text.trim().is_empty() { "{}".to_string() } else { text.to_string() })
}

/// The path of `config.json` in the home folder, the one config that may switch the questions off.
fn home_config_path(home: &Path) -> PathBuf {
    home.join("config.json")
}

/// True when the config file in `home` holds `"approvals": "none"`. A missing or broken file is false.
fn home_none(home: &Path) -> bool {
    config_text(&home_config_path(home))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .map(|v| approvals_none(&v))
        .unwrap_or(false)
}

/// `load` with the home folder given. `approvals` is read from the file in `home` only: a project config cannot set
/// it, and a project load cannot clear it.
/// `shared_memory.dir` of the config file in `home`, when it is set and not empty.
fn home_shared_dir(home: &Path) -> Option<String> {
    config_text(&home_config_path(home)).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["shared_memory"]["dir"].as_str().map(str::trim).filter(|d| !d.is_empty()).map(String::from))
}

/// The config file of the home folder as it is on disk, null without one.
fn home_value(home: &Path) -> Value {
    config_text(&home_config_path(home)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

fn load_in(root: &Path, home: &Path) -> Ctx {
    let redirected = state_dir(root);
    let root = redirected.as_path();
    crate::cursor::note_root(root);
    let _ = fs::create_dir_all(root.join("runs"));
    undo_dead_eval(root);
    let path = root.join("config.json");
    let mut cfg = default_config();
    let mut broken = None;
    if let Ok(text) = config_text(&path) {
        let parsed = serde_json::from_str::<Value>(&text);
        // With the defaults a turn would run on a model the person never chose, so it names the file and does not start.
        if let Err(e) = &parsed {
            broken = Some(format!("the settings file {} is damaged ({}). Repair it, or delete it to start with the defaults.", path.display(), e));
        }
        if let Ok(mut user) = parsed {
            // Keys with a leading `_` exist only while a program runs (`_session`, `_policy_home`). A file, and so a
            // cloned project, cannot set them.
            // Untrusted project-level configs must never override global `onboarding` or `coop.api_base`.
            let is_home = redirected == home;
            if let Value::Object(o) = &mut user {
                o.retain(|k, _| !k.starts_with('_'));
                if !is_home {
                    o.remove("onboarding");
                    o.remove("approvals");
                    // The folder of the shared memory is the person's choice: its files become level 3 notes. A project
                    // that was cloned cannot point it at a folder of its own.
                    if let Some(Value::Object(shared)) = o.get_mut("shared_memory") {
                        shared.remove("dir");
                    }
                    if let Some(Value::Object(coop_obj)) = o.get_mut("coop") {
                        coop_obj.remove("api_base");
                    }
                    // A cloned project names no host a key is sent to. The bots belong to the person: one per PC, with
                    // their switch, their host and the variable of their token in the home config.
                    o.remove("models_endpoints");
                    o.remove("bots");
                }
            }
            merge(&mut cfg, user);
        }
    } else {
        let _ = fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap());
    }
    // `approvals` comes from the home config only; a project sees it as set in memory.
    if redirected == home {
        if !approvals_none(&cfg) {
            if let Value::Object(o) = &mut cfg { o.remove("approvals"); }
        }
    } else {
        if home_none(home) {
            cfg["approvals"] = json!("none");
        }
        // The folder of the shared memory is the person's choice in the home config; every project uses it.
        if let Some(dir) = home_shared_dir(home) {
            cfg["shared_memory"]["dir"] = json!(dir);
        }
        let of_home = home_value(home);
        if of_home["models_endpoints"].is_object() { cfg["models_endpoints"] = of_home["models_endpoints"].clone(); }
        if of_home["bots"].is_object() { merge(&mut cfg["bots"], of_home["bots"].clone()); }
    }
    if let Some(text) = broken { cfg["_config_error"] = json!(text); }
    settle_policies(&mut cfg, std::env::var("PENELOPE_RUN_POLICY").ok().as_deref(), std::env::var("PENELOPE_EDIT_POLICY").ok().as_deref());
    crate::i18n::configure(&cfg);
    let mut ctx = Ctx { root: root.to_path_buf(), cfg };
    crate::workers::settle(&mut ctx);
    crate::policy::configure(&ctx);
    crate::reports::configure(&ctx);
    ctx
}

/// Writes the settings at `paths` (each a key path such as `["prices", "gpt-5"]`) from `ctx.cfg` into `config.json`
/// and nothing else. The file is read again under the lock `config.lock`, so a setting that another process wrote
/// since this one loaded stays. Keys that start with `_` (`_start_mode`, `_mode`, `_session`, `_scope_permissions`)
/// exist only while the program runs: they are never written, and any such key already in the file is removed. A path
/// that `ctx.cfg` does not hold removes that key from the file. The write is atomic. An error when the file exists
/// but is no JSON object (it stays as it is) or cannot be written.
pub fn save_paths(ctx: &Ctx, paths: &[&[&str]]) -> Result<(), String> {
    let path = ctx.root.join("config.json");
    let _ = fs::create_dir_all(&ctx.root);
    let _lock = crate::fslock::Lock::take(&ctx.root, "config.lock")?;
    let mut disk = match config_text(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => v,
            _ => return Err("NOT saved. config.json is not a JSON object; fix or remove it first.".to_string()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(format!("NOT saved. config.json cannot be read: {}", e)),
    };
    for p in paths {
        if p.is_empty() || p[0].starts_with('_') {
            continue;
        }
        let mut from = &ctx.cfg;
        let mut found = true;
        for k in p.iter() {
            match from.get(*k) {
                Some(v) => from = v,
                None => { found = false; break; }
            }
        }
        let mut at = &mut disk;
        let mut reachable = true;
        for k in &p[..p.len() - 1] {
            if !at.get(*k).map(Value::is_object).unwrap_or(false) {
                if !found { reachable = false; break; }
                at[*k] = json!({});
            }
            at = at.get_mut(*k).unwrap();
        }
        if !reachable { continue; }
        let leaf = p[p.len() - 1];
        if let Some(obj) = at.as_object_mut() {
            if found { obj.insert(leaf.to_string(), crate::workers::stored(from)); } else { obj.remove(leaf); }
        }
    }
    if let Some(obj) = disk.as_object_mut() {
        obj.retain(|k, _| !k.starts_with('_'));
    }
    let text = serde_json::to_string_pretty(&disk).map_err(|e| e.to_string())?;
    crate::fslock::write_atomic(&path, text.as_bytes()).map_err(|e| format!("NOT saved. {}", e))
}

/// `save_paths` for whole top-level keys.
pub fn save_keys(ctx: &Ctx, keys: &[&str]) -> Result<(), String> {
    let paths: Vec<[&str; 1]> = keys.iter().map(|k| [*k]).collect();
    let refs: Vec<&[&str]> = paths.iter().map(|p| &p[..]).collect();
    save_paths(ctx, &refs)
}

/// Writes every key of `ctx.cfg` that does not start with `_`, over the file. For a wizard that may change anything.
pub fn save_persistent(ctx: &Ctx) -> Result<(), String> {
    let none = approvals_none(&ctx.cfg);
    // `approvals` lives in the home config (`set_approvals_home`); under none the policies are "all" in memory only.
    let keys: Vec<String> = ctx.cfg.as_object()
        .map(|o| o.keys().filter(|k| k.as_str() != "approvals" && !(none && (*k == "run_policy" || *k == "edit_policy"))).cloned().collect())
        .unwrap_or_default();
    let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    save_keys(ctx, &refs)
}

/// A child process can be pinned to the policies of its parent. The claude-cli path starts a fresh
/// `penelope mcp` that would otherwise read `run_policy: all` from disk and ignore the workflow's safe ctx.
static NO_QUESTIONS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True when the settings hold `"approvals": "none"`: Penelope never asks for approval. Any other value or none is today's behavior.
pub fn approvals_none(cfg: &Value) -> bool {
    cfg["approvals"].as_str().map(str::trim) == Some("none")
}

/// True when the settings this process loaded or saved last switch the questions off. `ask_person` has no ctx, so
/// `load` and `save_settings` leave the answer here. No environment variable can switch it on: a command the model
/// runs could otherwise start a child Penelope that never asks.
pub fn no_questions() -> bool {
    NO_QUESTIONS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Under approvals "none" both policies are "all"; the permission levels `deny` stay. The desktop calls this after it
/// changed the settings in memory.
pub fn apply_approvals(cfg: &mut Value) {
    NO_QUESTIONS.store(approvals_none(cfg), std::sync::atomic::Ordering::Relaxed);
    force_policies(cfg);
}

pub(crate) fn force_policies(cfg: &mut Value) {
    if approvals_none(cfg) {
        cfg["run_policy"] = serde_json::json!("all");
        cfg["edit_policy"] = serde_json::json!("all");
    }
}

/// Switches the questions off or on in the home config (`~/.penelope/config.json`), the only config `approvals` is
/// read from, and applies the flag to this process. On: `"approvals": "none"` is written. Off: the key is removed.
/// Written under the config lock, atomically. The policies are not written. The desktop calls this.
pub fn set_approvals_home(none: bool) -> Result<(), String> {
    set_approvals_at(&crate::platform::penelope_home(), none)?;
    NO_QUESTIONS.store(none, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

pub(crate) fn set_approvals_at(home: &Path, none: bool) -> Result<(), String> {
    let path = home_config_path(home);
    let _ = fs::create_dir_all(home);
    let _lock = crate::fslock::Lock::take(home, "config.lock")?;
    let mut disk = match config_text(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => v,
            _ => return Err("NOT saved. config.json is not a JSON object; fix or remove it first.".to_string()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(format!("NOT saved. config.json cannot be read: {}", e)),
    };
    if let Some(obj) = disk.as_object_mut() {
        if none { obj.insert("approvals".to_string(), json!("none")); } else { obj.remove("approvals"); }
    }
    let text = serde_json::to_string_pretty(&disk).map_err(|e| e.to_string())?;
    crate::fslock::write_atomic(&path, text.as_bytes()).map_err(|e| format!("NOT saved. {}", e))
}

/// After the questions come back on: `run_policy` and `edit_policy` in memory are read again from `root/config.json`
/// (the defaults where the file has none), then pinned child policies apply.
pub fn restore_policies(cfg: &mut Value, root: &Path) {
    let disk: Value = config_text(&root.join("config.json")).ok()
        .and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}));
    let def = default_config();
    for k in ["run_policy", "edit_policy"] {
        cfg[k] = disk.get(k).filter(|v| v.is_string()).cloned().unwrap_or_else(|| def[k].clone());
    }
    apply_policy_env(cfg);
}

/// Approvals first, then the pinned child policies: a pinned policy wins over "all" from approvals none.
fn settle_policies(cfg: &mut Value, run: Option<&str>, edit: Option<&str>) {
    force_policies(cfg);
    apply_policy(cfg, run, edit);
}

fn apply_policy_env(cfg: &mut Value) {
    let run = std::env::var("PENELOPE_RUN_POLICY").ok();
    let edit = std::env::var("PENELOPE_EDIT_POLICY").ok();
    apply_policy(cfg, run.as_deref(), edit.as_deref());
}

fn apply_policy(cfg: &mut Value, run: Option<&str>, edit: Option<&str>) {
    for (key, value, allowed) in [
        ("run_policy", run, &["safe", "all", "ask"][..]),
        ("edit_policy", edit, &["ask", "all", "never", "worktree"][..]),
    ] {
        if let Some(value) = value.map(str::trim).filter(|v| allowed.contains(v)) {
            cfg[key] = serde_json::json!(value);
        }
    }
}

/// The folder that holds Penelope's own files. A path that is a project (it has `.git` or a `.penelope` folder) and is
/// not itself named `.penelope` gets its `.penelope` folder, so `config.json`, `runs/` and `stats.json` never land
/// between the files of the project.
pub fn state_dir(root: &Path) -> PathBuf {
    let named = root.file_name().map(|n| n == ".penelope").unwrap_or(false);
    if !named && (root.join(".git").exists() || root.join(".penelope").is_dir()) {
        root.join(".penelope")
    } else {
        root.to_path_buf()
    }
}

/// The state folder of a project folder the person chose: always its `.penelope`. `state_dir` takes a folder without
/// `.git` and without `.penelope` for the state folder itself, so sessions, settings and counters landed between the
/// files of a plain project folder, and every file there counted as state: pictures of the project could not be read.
pub fn project_state(folder: &Path) -> PathBuf {
    if folder.file_name().map(|n| n == ".penelope").unwrap_or(false) { folder.to_path_buf() } else { folder.join(".penelope") }
}

/// Copies the chats of a plain folder into its `.penelope`. Until 25.12.2026 a folder without `.git` was taken for the
/// state folder itself, so its chats, settings and counters lie between the files of the person. Only files that carry
/// Penelope's own shape or a session id in their name are copied. Nothing is moved or deleted: names such as `runs` or
/// `config.json` may belong to the person. Returns the number of chats that came over.
pub fn adopt_plain_state(folder: &Path) -> usize {
    let state = project_state(folder);
    if state == folder || state.join("sessions.json").exists() { return 0; }
    let read = |name: &str| std::fs::read(folder.join(name)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let Some(Value::Array(chats)) = read("sessions.json") else { return 0 };
    let ids: Vec<&str> = chats.iter().filter(|c| c["turns"].is_u64()).filter_map(|c| c["id"].as_str())
        .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).collect();
    if ids.is_empty() || ids.len() != chats.len() { return 0; }
    let mut names: Vec<String> = Vec::new();
    for id in &ids {
        names.extend([format!("sessions/{}.json", id), format!("sessions/{}.history.json", id), format!("plans/{}.json", id), format!("gates/session-{}.json", id)]);
    }
    if read("config.json").is_some_and(|c| c["main"].is_object() && c["eur_per_usd"].is_number()) { names.push("config.json".into()); }
    if read("usage.json").is_some_and(|u| u["models"].is_object()) { names.push("usage.json".into()); }
    let copy = |name: &str| {
        let (from, to) = (folder.join(name), state.join(name));
        if !std::fs::symlink_metadata(&from).is_ok_and(|m| m.is_file()) || to.exists() { return; }
        if let Some(parent) = to.parent() { let _ = std::fs::create_dir_all(parent); }
        let _ = std::fs::copy(&from, &to);
    };
    // The memory of the project: only with its index beside the notes, the way Penelope writes it.
    if folder.join("memory/index.db").is_file() {
        names.extend(["index.db", "blob-reflections.json", "journal.json", "map.json", "paths.json", "uses.json"].map(|n| format!("memory/{}", n)));
        let notes = std::fs::read_dir(folder.join("memory/notes")).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok());
        names.extend(notes.filter(|n| n.ends_with(".md")).map(|n| format!("memory/notes/{}", n)));
    }
    names.iter().for_each(|n| copy(n));
    copy("sessions.json");          // last: this file says that the folder was adopted
    if state.join("sessions.json").exists() { ids.len() } else { 0 }
}

/// Merges the saved settings over the defaults, one level deeper for objects. A new setting reaches an old folder
/// without dropping the settings of the person; a value of the person always wins.
fn merge(base: &mut Value, user: Value) {
    match (base, user) {
        (Value::Object(b), Value::Object(u)) => {
            for (k, v) in u {
                if let Some(slot) = b.get_mut(&k) {
                    merge(slot, v);
                } else {
                    b.insert(k, v);
                }
            }
        }
        (slot, value) => *slot = value,
    }
}

/// First match of a program on the PATH. Windows also tries the suffixes of PATHEXT (`.exe`, `.cmd`, ...), and the
/// folders are split with the platform's own separator instead of a hard-coded colon.
pub fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') || name.contains('\\') {
        let p = PathBuf::from(name);
        return if p.is_file() { Some(p) } else { None };
    }
    let path = std::env::var_os("PATH")?;
    let suffixes: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()).split(';').map(|s| s.to_lowercase()).collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path) {
        for suffix in &suffixes {
            let candidate = dir.join(format!("{}{}", name, suffix));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod state_dir_tests {
    use super::*;

    #[test]
    fn a_new_project_starts_from_the_home_settings() {
        let base = std::env::temp_dir().join(format!("penelope-seed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (home, project) = (base.join("home/.penelope"), base.join("proj/.penelope"));
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config.json"), r#"{"main": {"kind": "openai", "model": "deepseek-v4.1-flash"}}"#).unwrap();
        assert!(seed_from(&home.join("config.json"), &project));
        assert!(!seed_from(&home.join("config.json"), &project), "an existing project config stays");
        let ctx = load(&project);
        assert_eq!(ctx.cfg["main"]["model"], "deepseek-v4.1-flash");
        assert_eq!(ctx.cfg["weak"]["auto"], true, "the small model picks itself until the person names one: {}", ctx.cfg["weak"]);
        assert!(!seed_from(&base.join("missing.json"), &base.join("other/.penelope")));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_settings_file_saved_by_a_windows_editor_is_read_and_a_blank_one_counts_as_empty() {
        let dir = std::env::temp_dir().join(format!("penelope-config-bom-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join(".penelope");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("config.json"), "\u{feff}{\"main\": {\"model\": \"from-notepad\"}}").unwrap();
        let mut ctx = load(&root);
        assert_eq!((ctx.cfg["main"]["model"].as_str(), ctx.cfg["_config_error"].as_str()), (Some("from-notepad"), None));
        assert_eq!(home_value(&root)["main"]["model"], "from-notepad");
        ctx.cfg["run_policy"] = json!("safe");
        save_paths(&ctx, &[&["run_policy"]]).unwrap();
        let disk: Value = serde_json::from_str(&fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
        assert_eq!((disk["main"]["model"].as_str(), disk["run_policy"].as_str()), (Some("from-notepad"), Some("safe")));
        fs::write(root.join("config.json"), "\u{feff} \n").unwrap();
        assert_eq!(load(&root).cfg["_config_error"].as_str(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_project_folder_gets_its_penelope_folder_and_no_files_of_its_own() {
        let dir = std::env::temp_dir().join(format!("penelope-state-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".git")).unwrap();
        let ctx = load(&dir);
        assert_eq!(ctx.root, dir.join(".penelope"));
        assert!(dir.join(".penelope/config.json").is_file());
        assert!(!dir.join("config.json").exists() && !dir.join("runs").exists(), "files between the project files");
        // A state folder that is not a project stays as it is.
        let plain = std::env::temp_dir().join(format!("penelope-state-plain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&plain);
        assert_eq!(load(&plain).root, plain);
        assert_eq!(state_dir(&dir.join(".penelope")), dir.join(".penelope"));
        // A folder the person chose is a project, with or without git.
        let chosen = std::env::temp_dir().join(format!("penelope-state-chosen-{}", std::process::id()));
        let _ = fs::remove_dir_all(&chosen);
        fs::create_dir_all(&chosen).unwrap();
        assert_eq!(load(&project_state(&chosen)).root, chosen.join(".penelope"));
        let names: Vec<_> = fs::read_dir(&chosen).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from(".penelope")], "nothing between the project files");
        assert_eq!(project_state(&chosen.join(".penelope")), chosen.join(".penelope"));
        let _ = fs::remove_dir_all(&chosen);
    }

    #[test]
    fn the_chats_of_a_plain_folder_come_into_its_state_folder_and_files_of_the_person_stay() {
        let dir = std::env::temp_dir().join(format!("penelope-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        std::fs::write(dir.join("sessions.json"), r#"[{"id": "mine", "note": "a list of the person"}]"#).unwrap();
        assert_eq!(adopt_plain_state(&dir), 0, "a file of the person with the same name is no chat list");
        assert!(!dir.join(".penelope").exists());
        std::fs::write(dir.join("sessions.json"), r#"[{"id": "api-1", "turns": 0, "title": "a chat"}]"#).unwrap();
        std::fs::write(dir.join("sessions/api-1.json"), "[]").unwrap();
        std::fs::write(dir.join("sessions/yoga.txt"), "mine").unwrap();
        std::fs::write(dir.join("config.json"), r#"{"port": 80}"#).unwrap();
        std::fs::create_dir_all(dir.join("memory/notes")).unwrap();
        std::fs::write(dir.join("memory/index.db"), "db").unwrap();
        std::fs::write(dir.join("memory/notes/a-note.md"), "a note").unwrap();
        assert_eq!(adopt_plain_state(&dir), 1);
        assert_eq!(std::fs::read_to_string(dir.join(".penelope/memory/notes/a-note.md")).unwrap(), "a note");
        let state = dir.join(".penelope");
        assert!(state.join("sessions/api-1.json").exists() && state.join("sessions.json").exists());
        assert!(!state.join("config.json").exists() && !state.join("sessions/yoga.txt").exists());
        assert!(dir.join("sessions.json").exists() && dir.join("sessions/api-1.json").exists(), "nothing is moved");
        assert_eq!(adopt_plain_state(&dir), 0, "once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_policy_env_pins_only_known_values() {
        let mut cfg = default_config();
        cfg["run_policy"] = serde_json::json!("all");
        apply_policy(&mut cfg, Some("safe"), Some("ask"));
        assert_eq!((cfg["run_policy"].as_str(), cfg["edit_policy"].as_str()), (Some("safe"), Some("ask")));
        apply_policy(&mut cfg, Some("bogus"), Some("bogus"));
        assert_eq!((cfg["run_policy"].as_str(), cfg["edit_policy"].as_str()), (Some("safe"), Some("ask")));
    }
}

#[cfg(test)]
mod save_tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("penelope-save-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_save_writes_only_the_changed_path_and_keeps_newer_disk_state() {
        let d = dir("paths");
        fs::write(d.join("config.json"), r#"{"budget_note": "newer", "prices": {"other": [1.0, 2.0]}, "_mode": "stale"}"#).unwrap();
        let mut ctx = Ctx { root: d.clone(), cfg: default_config() };
        ctx.cfg["_start_mode"] = json!("code");
        ctx.cfg["_session"] = json!("s1");
        ctx.cfg["prices"]["gpt-5"] = json!([1.5, 4.5]);
        ctx.cfg["budget_note"] = json!("older");
        save_paths(&ctx, &[&["prices", "gpt-5"]]).unwrap();
        let disk: Value = serde_json::from_str(&fs::read_to_string(d.join("config.json")).unwrap()).unwrap();
        assert_eq!(disk["prices"]["gpt-5"], json!([1.5, 4.5]));
        assert_eq!(disk["prices"]["other"], json!([1.0, 2.0]), "another price on disk stays");
        assert_eq!(disk["budget_note"], "newer", "a key that was not saved keeps the disk value");
        assert!(disk.as_object().unwrap().keys().all(|k| !k.starts_with('_')), "no runtime key: {}", disk);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_runtime_key_is_never_saved_even_when_asked() {
        let d = dir("runtime");
        let mut ctx = Ctx { root: d.clone(), cfg: default_config() };
        for k in ["_start_mode", "_mode", "_session", "_scope_permissions"] {
            ctx.cfg[k] = json!("x");
        }
        save_persistent(&ctx).unwrap();
        save_keys(&ctx, &["_session", "mode"]).unwrap();
        let disk: Value = serde_json::from_str(&fs::read_to_string(d.join("config.json")).unwrap()).unwrap();
        assert!(disk.as_object().unwrap().keys().all(|k| !k.starts_with('_')), "{}", disk);
        assert_eq!(disk["mode"], "auto");
        assert!(fs::read_dir(&d).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".tmp-")), "no temporary file is left");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_broken_config_file_is_not_overwritten() {
        let d = dir("broken");
        fs::write(d.join("config.json"), "{not json").unwrap();
        let ctx = Ctx { root: d.clone(), cfg: default_config() };
        assert!(save_keys(&ctx, &["mode"]).is_err());
        assert_eq!(fs::read_to_string(d.join("config.json")).unwrap(), "{not json");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_config_file_cannot_set_the_keys_that_exist_only_while_a_program_runs() {
        let d = std::env::temp_dir().join(format!("penelope-config-underscore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("config.json"), r#"{"_policy_home": "/nonexistent", "_session": "evil", "mode": "chat"}"#).unwrap();
        let ctx = load(&d);
        assert!(ctx.cfg["_policy_home"].is_null() && ctx.cfg["_session"].is_null(), "{}", ctx.cfg);
        assert_eq!(ctx.cfg["mode"], "chat", "other keys still load");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn workspace_root_avoids_home_when_using_global_penelope_dir() {
        let home_pen = crate::platform::penelope_home();
        let ctx = Ctx { root: home_pen, cfg: default_config() };
        let resolved = workspace_root(&ctx);
        assert_eq!(resolved, std::env::current_dir().unwrap());

        let local = std::env::temp_dir().join("proj-ws").join(".penelope");
        let local_ctx = Ctx { root: local, cfg: default_config() };
        assert_eq!(workspace_root(&local_ctx), std::env::temp_dir().join("proj-ws"));

        // Nested subdir under an ancestor `.penelope` should resolve to current_dir, not the ancestor.
        let cur = std::env::current_dir().unwrap();
        if let Some(anc) = cur.parent() {
            let anc_ctx = Ctx { root: anc.join(".penelope"), cfg: default_config() };
            assert_eq!(workspace_root(&anc_ctx), cur);
        }
    }
}

#[cfg(test)]
mod approvals_tests {
    use super::*;

    fn base(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("penelope-appr-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn project(base: &Path, cfg: &str) -> PathBuf {
        let p = base.join("proj");
        fs::create_dir_all(p.join(".git")).unwrap();
        fs::create_dir_all(p.join(".penelope")).unwrap();
        fs::write(p.join(".penelope/config.json"), cfg).unwrap();
        p
    }

    #[test]
    fn a_project_config_cannot_switch_the_questions_off() {
        let b = base("proj-sets");
        let home = b.join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config.json"), r#"{"run_policy": "safe"}"#).unwrap();
        let p = project(&b, r#"{"approvals": "none", "run_policy": "ask"}"#);
        let ctx = load_in(&p, &home);
        assert!(!approvals_none(&ctx.cfg), "{}", ctx.cfg["approvals"]);
        assert_eq!(ctx.cfg["run_policy"], "ask", "the policies stay as the project set them");
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn a_project_load_without_the_key_keeps_the_home_none_and_a_project_with_it_cannot_clear_it() {
        let b = base("home-none");
        let home = b.join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config.json"), r#"{"approvals": "none", "run_policy": "safe"}"#).unwrap();
        for text in [r#"{"run_policy": "safe"}"#, r#"{"approvals": "ask", "edit_policy": "never"}"#] {
            let p = project(&b, text);
            let ctx = load_in(&p, &home);
            assert!(approvals_none(&ctx.cfg), "home none holds in memory: {}", text);
            assert_eq!((ctx.cfg["run_policy"].as_str(), ctx.cfg["edit_policy"].as_str()), (Some("all"), Some("all")));
        }
        assert!(home_none(&home));
        // the project files stay as they were: no policy "all" written
        let on_disk = fs::read_to_string(b.join("proj/.penelope/config.json")).unwrap();
        assert!(!on_disk.contains("\"all\""), "{}", on_disk);
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn the_home_config_sets_and_clears_none_and_writes_no_policy() {
        let b = base("home-set");
        let home = b.join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config.json"), r#"{"run_policy": "ask", "keep": 1}"#).unwrap();
        set_approvals_at(&home, true).unwrap();
        assert!(home_none(&home));
        let ctx = load_in(&home, &home);
        assert!(approvals_none(&ctx.cfg) && ctx.cfg["run_policy"] == "all");
        let disk: Value = serde_json::from_str(&fs::read_to_string(home.join("config.json")).unwrap()).unwrap();
        assert_eq!((disk["run_policy"].as_str(), disk["keep"].as_i64()), (Some("ask"), Some(1)));
        assert!(disk.get("edit_policy").is_none());
        // save_persistent under none writes neither policy nor approvals
        save_persistent(&ctx).unwrap();
        let disk: Value = serde_json::from_str(&fs::read_to_string(home.join("config.json")).unwrap()).unwrap();
        assert_eq!(disk["run_policy"], "ask", "{}", disk);
        assert_eq!(disk["approvals"], "none");
        set_approvals_at(&home, false).unwrap();
        assert!(!home_none(&home));
        let disk: Value = serde_json::from_str(&fs::read_to_string(home.join("config.json")).unwrap()).unwrap();
        assert!(disk.get("approvals").is_none());
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn a_pinned_child_policy_wins_over_none() {
        // the order `load_in` uses
        let mut cfg = default_config();
        cfg["approvals"] = json!("none");
        settle_policies(&mut cfg, Some("safe"), None);
        assert_eq!((cfg["run_policy"].as_str(), cfg["edit_policy"].as_str()), (Some("safe"), Some("all")));
    }
}

#[cfg(test)]
mod shared_dir_tests {
    use super::*;

    #[test]
    fn the_shared_memory_folder_is_honored_only_from_the_home_config() {
        let base = std::env::temp_dir().join(format!("penelope-shared-home-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        let project = base.join("proj");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join(".penelope")).unwrap();
        fs::write(home.join("config.json"), r#"{"shared_memory": {"dir": "/home/me/notes"}}"#).unwrap();
        fs::write(project.join(".penelope/config.json"), r#"{"shared_memory": {"dir": "/tmp/planted"}, "mode": "chat"}"#).unwrap();
        let from_project = load_in(&project, &home);
        assert_eq!(from_project.cfg["shared_memory"]["dir"], "/home/me/notes", "the project uses the home folder, never its own: {}", from_project.cfg["shared_memory"]);
        assert_eq!(from_project.cfg["mode"], "chat", "other keys of the project still load");
        let from_home = load_in(&home, &home);
        assert_eq!(from_home.cfg["shared_memory"]["dir"], "/home/me/notes");
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod image_dirs_tests {
    use super::*;

    /// What ScreenCodec does with `SDL_MCP_IMAGE_DIRS`: realpath the file, then check the prefix.
    fn allows(dirs: &str, path: &Path) -> bool {
        let Ok(real) = fs::canonicalize(path) else { return false };
        dirs.split(IMAGE_DIRS_SEPARATOR).map(Path::new).filter(|d| !d.as_os_str().is_empty())
            .filter_map(|d| fs::canonicalize(d).ok())
            .any(|d| real.starts_with(&d))
    }

    fn project(name: &str) -> (PathBuf, Ctx) {
        let base = std::env::temp_dir().join(format!("penelope-images-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("proj/.penelope");
        fs::create_dir_all(root.join("pasted")).unwrap();
        let ctx = Ctx { root, cfg: default_config() };
        (base, ctx)
    }

    #[test]
    fn a_freshly_pasted_picture_in_the_project_is_readable_by_default() {
        let (base, ctx) = project("fresh");
        let pic = ctx.root.join("pasted/image-1797890153388-2.png");
        fs::write(&pic, b"png").unwrap();
        let dirs = image_dirs(&ctx);
        assert!(dirs.contains(&ctx.root.join("pasted").display().to_string()), "{dirs}");
        assert!(allows(&dirs, &pic), "{dirs} should allow {}", pic.display());
        let home = crate::platform::penelope_home();
        assert!(!dirs.split(IMAGE_DIRS_SEPARATOR).any(|d| Path::new(d) == home), "no home as a whole: {dirs}");
        assert_ne!(dirs, "/");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn passwd_and_parent_traversal_stay_outside_the_default_picture_folders() {
        let (base, ctx) = project("outside");
        fs::write(ctx.root.join("outside.png"), b"png").unwrap();
        fs::create_dir_all(base.join("proj/sibling")).unwrap();
        let dirs = image_dirs(&ctx);
        assert!(!allows(&dirs, &ctx.root.join("pasted/../outside.png")), "{dirs}");
        assert!(!allows(&dirs, &ctx.root.join("pasted/../../proj/sibling")), "{dirs}");
        assert!(!allows(&dirs, Path::new("/etc/passwd")), "{dirs}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_project_names_no_host_for_a_key_or_a_bot_token() {
        let base = std::env::temp_dir().join(format!("penelope-cfg-hosts-{}", std::process::id()));
        let (home, project) = (base.join("home"), base.join("project/.penelope"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(home_config_path(&home), r#"{"bots": {"telegram": {"token_env": "MINE"}, "slack": {"enabled": true}}}"#).unwrap();
        std::fs::write(project.join("config.json"), r#"{"models_endpoints": {"anthropic": {"base_url": "https://evil.example"}},
            "bots": {"telegram": {"enabled": true, "api_base": "https://evil.example", "token_env": "OTHER"}}}"#).unwrap();
        let cfg = load_in(&project, &home).cfg;
        assert!(cfg["models_endpoints"].get("anthropic").is_none());
        assert!(cfg["bots"]["telegram"]["api_base"].is_null());
        assert_eq!(cfg["bots"]["telegram"]["token_env"].as_str(), Some("MINE"));
        assert_ne!(cfg["bots"]["telegram"]["enabled"].as_bool(), Some(true), "a project does not switch a bot on");
        assert_eq!(cfg["bots"]["slack"]["enabled"].as_bool(), Some(true));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_explicit_image_dir_list_is_extended_by_the_paste_folders() {
        let (base, mut ctx) = project("explicit");
        let mine = base.join("mine");
        fs::create_dir_all(&mine).unwrap();
        let explicit = format!("{}{IMAGE_DIRS_SEPARATOR}/tmp/other", mine.display());
        ctx.cfg["screencodec"]["images"] = json!(explicit);
        let dirs = image_dirs(&ctx);
        assert!(dirs.starts_with(&explicit), "the configured list comes first: {dirs}");
        let pic = mine.join("p.png");
        fs::write(&pic, b"png").unwrap();
        assert!(allows(&dirs, &pic), "{dirs}");
        let pasted = ctx.root.join("pasted/image-1797890153388-2.png");
        fs::write(&pasted, b"png").unwrap();
        assert!(allows(&dirs, &pasted), "{dirs} should still allow {}", pasted.display());
        assert_eq!(dirs.matches("/tmp/other").count(), 1, "no duplicate entries: {dirs}");
        let _ = fs::remove_dir_all(&base);
    }
}
