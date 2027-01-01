//! Permissions: one field per group of tools, each `allow`, `ask` or `deny`.
//!
//! The groups are the switches other harnesses show in their settings: web search, subagents, shell, file changes,
//! computer use, new extensions, external MCP tools and memory writes. The field sits in `config.json`:
//! `"permissions": {"web": "allow", "subagents": "ask", "tools": {"fetch": "deny"}}`. A tool name under `tools` wins
//! over its group.
//!
//! Three layers meet in `level`, and the strictest wins (`deny` over `ask` over `allow`):
//! 1. the settings of the person (`permissions` in `config.json`);
//! 2. the permissions of a cluster profile or factory, put into the copy of the settings as `_scope_permissions` for
//!    the time of the run;
//! 3. `PENELOPE_PERMISSIONS`, a JSON object in the environment, for a child process such as the MCP server of a
//!    `claude` turn.
//!
//! This layer only narrows. A tool on `allow` still passes the gates it had before: the yes for a file change, the run
//! policy for a command, the rights of a mode. `ask` puts one question through the shared question dialog, which the
//! terminal interface and Penelope Desktop both show. "Yes, for this session" counts for the chat that gave it and for
//! no other chat of the same process; "Yes, always" writes `allow` into `config.json`. Where nobody can answer (a factory
//! timer, a headless run), `ask` refuses the call, so a factory never waits for a person.

use crate::config::Ctx;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Allow,
    Ask,
    Deny,
}

/// The start of the line that names calls which a permission stopped.
pub(crate) fn not_run_words(lang: crate::i18n::Lang) -> &'static str {
    crate::i18n::pick(lang, "Not run, no approval", "Ohne Freigabe nicht ausgeführt", "No ejecutado, sin permiso")
}

impl Level {
    pub fn parse(text: &str) -> Option<Level> {
        match text.trim().to_ascii_lowercase().as_str() {
            "allow" | "on" | "yes" | "true" | "erlauben" => Some(Level::Allow),
            "ask" | "confirm" | "fragen" => Some(Level::Ask),
            "deny" | "off" | "no" | "false" | "verbieten" => Some(Level::Deny),
            _ => None,
        }
    }
    pub fn word(self) -> &'static str {
        match self {
            Level::Allow => "allow",
            Level::Ask => "ask",
            Level::Deny => "deny",
        }
    }
    fn from_value(v: &Value) -> Option<Level> {
        match v {
            Value::String(s) => Level::parse(s),
            Value::Bool(true) => Some(Level::Allow),
            Value::Bool(false) => Some(Level::Deny),
            _ => None,
        }
    }
}

pub struct Group {
    pub key: &'static str,
    pub label: &'static str,
    pub what: &'static str,
    pub tools: &'static [&'static str],
}

/// The groups in the order a settings screen shows them. A tool belongs to at most one group; a tool in no group
/// (read, find, plan, ...) has no switch and is always allowed by this layer.
pub const GROUPS: &[Group] = &[
    Group { key: "web", label: "Web search", what: "search the web, read pages, research and deep research, HTTP requests",
            tools: &["web_search", "fetch", "research", "deep_research", "http_request"] },
    Group { key: "subagents", label: "Subagents", what: "scouts, agents, hand-offs to another mode, messages to other sessions, clusters",
            tools: &["scout", "scouts", "agent", "agents_spawn", "hand_off", "session_message", "agent_send", "team_send", "mesh_request", "telemach_code", "cluster_start", "cluster_spawn", "cluster_respawn", "cluster_ask", "cluster_steer", "cluster_resume", "cluster_tail", "workflow_run", "task_add", "task_list", "task_done"] },
    Group { key: "shell", label: "Shell commands", what: "run commands, background jobs, fix checks and the tools Penelope wrote",
            tools: &["run", "job_start", "verify_fix"] },
    Group { key: "write", label: "File changes", what: "write, edit, unzip, undo, commit and pull requests",
            tools: &["write", "edit", "unzip", "undo", "git_commit", "pr_create", "pr_merge", "triangle_build"] },
    Group { key: "computer", label: "Computer use", what: "screen, pointer, clicks and the clipboard",
            tools: &["computer", "screen", "cursor", "clipboard"] },
    Group { key: "create", label: "New extensions", what: "new tools, skills, plugins, mods, factories, apps, workflows and cluster profiles",
            tools: &["tool_new", "skill_new", "plugin_new", "mod_new", "factory_new", "app_new", "cluster_profile", "workflow_new", "agent_create", "agent_configure", "agent_set_model", "team_create", "team_add", "team_remove"] },
    Group { key: "mcp", label: "External MCP tools", what: "call tools of connected MCP servers and add new servers",
            tools: &["mcp_call", "mcp_install", "plugin_install"] },
    Group { key: "memory", label: "Memory writes", what: "store and forget notes in the memory",
            tools: &["memory_note", "memory_forget"] },
];

pub fn group(key: &str) -> Option<&'static Group> {
    GROUPS.iter().find(|g| g.key == key)
}

pub fn group_of(tool: &str) -> Option<&'static Group> {
    GROUPS.iter().find(|g| g.tools.contains(&tool))
}

/// Whom a yes of this process covers.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Owner {
    /// One chat, by its session id. One process runs many chats: a new chat in the same window, editor sessions, agents.
    Chat(String),
    /// Every chat of one settings folder: an `allow` written by this process counts before the other chats reload.
    Folder(std::path::PathBuf),
}

static YES: Mutex<Option<HashSet<(Owner, String)>>> = Mutex::new(None);

fn has_yes(owner: Owner, key: &str) -> bool {
    YES.lock().map(|s| s.as_ref().map(|set| set.contains(&(owner, key.to_string()))).unwrap_or(false)).unwrap_or(false)
}

fn keep_yes(owner: Owner, key: &str) {
    if let Ok(mut s) = YES.lock() {
        s.get_or_insert_with(HashSet::new).insert((owner, key.to_string()));
    }
}
/// One question at a time: two calls of the main turn that hit the same `ask` wait for the first answer.
static ASKING: Mutex<()> = Mutex::new(());

/// The chat session of this copy of the settings: the chat a turn runs inside (`name_session`), else `_session`, else
/// the same two from the environment of a child process. Empty before the first turn has an id.
fn session_id(ctx: &Ctx) -> String {
    ["_grant_session", "_session"].iter().find_map(|k| ctx.cfg[*k].as_str().filter(|s| !s.is_empty()).map(str::to_string))
        .or_else(|| [OWNER_ENV, "PENELOPE_SESSION"].iter().find_map(|k| std::env::var(k).ok().filter(|s| !s.trim().is_empty())))
        .unwrap_or_default()
}

/// The variable that names a child process the chat whose answers count there.
pub const OWNER_ENV: &str = "PENELOPE_GRANT_SESSION";

/// `OWNER_ENV` for a process that works for this chat with settings of its own from disk: a workflow run, a cluster
/// part on the `claude` command. None before the chat has an id.
pub fn owner_env(ctx: &Ctx) -> Option<(&'static str, String)> {
    let id = session_id(ctx);
    (!id.is_empty()).then_some((OWNER_ENV, id))
}

/// For a shell command of a turn. A process that works for another chat (a workflow run) names that chat in its
/// environment; a Penelope program in the shell of a stored agent must ask for the agent. A command of a guardian review
/// gets a Penelope folder of its own. Every command carries the mark by which `ending` knows the programs of a chat.
pub fn own_shell(ctx: &Ctx, cmd: &mut std::process::Command) {
    cmd.env(crate::ending::MARK, crate::ending::owner(ctx));
    if ctx.cfg["_task_workspace"].is_string() {
        cmd.env("PENELOPE_HOME", crate::blobtasks::review_home());
    }
    if [OWNER_ENV, "PENELOPE_SESSION"].iter().any(|k| std::env::var_os(k).is_some()) {
        if let Some((key, id)) = owner_env(ctx) {
            cmd.env(key, id);
        }
    }
}

/// What narrows this turn beyond the settings on disk (a profile, the approval mode of an agent, a parent process), as
/// the value of `PENELOPE_PERMISSIONS`. For a process that reads config.json itself: it gets no older copy of that file.
pub fn narrowing(ctx: &Ctx) -> Option<String> {
    let mut layers = ctx.clone();
    layers.cfg["permissions"] = Value::Null;
    env_value(&layers)
}

/// Names the session of a turn. A turn that runs inside another chat (the finish step of an agent takes a new session
/// each time) keeps that chat as the owner of the permission answers, so the person is not asked again in every step.
pub fn name_session(ctx: &mut Ctx, id: &str) {
    let outer = ctx.cfg["_session"].as_str().filter(|s| !s.is_empty() && *s != id).map(str::to_string);
    if let (Some(outer), true) = (outer, ctx.cfg["_grant_session"].is_null()) {
        ctx.cfg["_grant_session"] = json!(outer);
    }
    ctx.cfg["_session"] = json!(id);
}

fn has_owner(ctx: &Ctx) -> bool {
    ["_grant_session", "_session"].iter().any(|k| ctx.cfg[*k].as_str().map(|s| !s.is_empty()).unwrap_or(false))
}

/// An MCP server without a session from its caller (the first turn of a `claude` chat, the stream server) serves one
/// chat. It gets an owner of its own, so the turns it hands off keep the answers. The id is new for every process: a
/// process number comes back, and the grants file keeps its entries for a week.
pub fn own_process(ctx: &mut Ctx) {
    if !has_owner(ctx) {
        ctx.cfg["_grant_session"] = json!(crate::sessions::new_id().replacen("api-", "mcp-", 1));
    }
}

/// A hand-off the person starts from a chat (`/send`, Penelope Desktop) names that chat only as the caller. Its answers
/// count in the sub-session, as they do when the model hands off.
pub fn inside_caller(ctx: &mut Ctx) {
    if !has_owner(ctx) {
        if let Some(id) = ctx.cfg["_caller_session"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string) {
            ctx.cfg["_grant_session"] = json!(id);
        }
    }
}

/// The same chat goes on under another session id, because its model moved between the `claude` command and an
/// endpoint. The answers of the person and the agents it started move with it.
pub fn carry_session(ctx: &Ctx, old: &str, new: &str) {
    if old.is_empty() || new.is_empty() || old == new {
        return;
    }
    crate::plan::carry(ctx, old, new);
    crate::tools::bg_carry(old, new);
    let mut keys: HashSet<String> = YES.lock().ok().and_then(|s| s.as_ref().map(|set| {
        set.iter().filter(|(o, _)| *o == Owner::Chat(old.to_string())).map(|(_, k)| k.clone()).collect()
    })).unwrap_or_default();
    keys.extend(read_grants(ctx)[old]["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str().map(str::to_string)));
    let mut next = ctx.clone();
    next.cfg["_grant_session"] = json!(new);
    for key in &keys {
        grant_session_in(&next, key);
    }
}

/// "Yes, for this session" outlives one process: a `claude` turn runs its tools in a new MCP child every turn, so the
/// grant is kept in `permission-grants.json` under the session id as well as in memory.
fn grants_path(ctx: &Ctx) -> std::path::PathBuf {
    ctx.root.join("permission-grants.json")
}

fn read_grants(ctx: &Ctx) -> Value {
    std::fs::read_to_string(grants_path(ctx)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}))
}

fn session_has(ctx: &Ctx, key: &str) -> bool {
    let id = session_id(ctx);
    if has_yes(Owner::Chat(id.clone()), key) {
        return true;
    }
    !id.is_empty() && read_grants(ctx)[&id]["keys"].as_array().map(|a| a.iter().any(|k| k.as_str() == Some(key))).unwrap_or(false)
}

/// The keys with this prefix that the person said yes to in this chat, without the prefix and sorted.
pub fn session_keys(ctx: &Ctx, prefix: &str) -> Vec<String> {
    let id = session_id(ctx);
    let mut out: Vec<String> = YES.lock().ok().and_then(|s| s.as_ref().map(|set| {
        set.iter().filter(|(o, _)| *o == Owner::Chat(id.clone())).filter_map(|(_, k)| k.strip_prefix(prefix).map(str::to_string)).collect()
    })).unwrap_or_default();
    if !id.is_empty() {
        out.extend(read_grants(ctx)[&id]["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str()?.strip_prefix(prefix).map(str::to_string)));
    }
    out.sort();
    out.dedup();
    out
}

/// True when this process wrote `allow` for the field that asks and this chat's copy of the settings is older. The file
/// must still say allow, since another process or an editor can take it back. The layers of a profile or a parent
/// process still narrow.
fn allowed_since(ctx: &Ctx, tool: &str) -> bool {
    let target = always_target(ctx, tool);
    if !has_yes(Owner::Folder(ctx.root.clone()), &target)
        || layer_level(&raw_config(ctx)["permissions"], tool) != Some(Level::Allow) {
        return false;
    }
    let mut now = ctx.clone();
    match target.strip_prefix("tools.") {
        Some(name) => now.cfg["permissions"]["tools"][name] = json!(Level::Allow.word()),
        None => now.cfg["permissions"][target.as_str()] = json!(Level::Allow.word()),
    }
    level(&now, tool) == Level::Allow
}

/// True when a call on `ask` needs no question: this chat has a yes, or the settings say allow by now.
fn answered(ctx: &Ctx, tool: &str) -> bool {
    session_has(ctx, &grant_key(tool)) || allowed_since(ctx, tool)
}

/// The settings changed: an `allow` counts at once in every chat of this folder, anything else takes that back.
fn note_setting(ctx: &Ctx, target: &str, allow: bool) {
    let owner = Owner::Folder(ctx.root.clone());
    if allow {
        keep_yes(owner, target);
    } else if let Ok(mut s) = YES.lock() {
        if let Some(set) = s.as_mut() {
            set.remove(&(owner, target.to_string()));
        }
    }
}

/// Marks a grant for this chat session: in memory and, with a session id, in the grants file. Entries older than a
/// week are dropped on each write.
pub fn grant_session_in(ctx: &Ctx, key: &str) {
    let id = session_id(ctx);
    keep_yes(Owner::Chat(id.clone()), key);
    if id.is_empty() {
        return;
    }
    let Ok(_lock) = crate::fslock::Lock::take(&ctx.root, "permission-grants.lock") else { return };
    let mut all = read_grants(ctx);
    let now = crate::ask::now_secs();
    if let Some(map) = all.as_object_mut() {
        map.retain(|_, v| now.saturating_sub(v["at"].as_u64().unwrap_or(0)) < 7 * 24 * 3600);
    }
    let mut keys: Vec<Value> = all[&id]["keys"].as_array().cloned().unwrap_or_default();
    if !keys.iter().any(|k| k.as_str() == Some(key)) {
        keys.push(json!(key));
    }
    all[&id] = json!({"keys": keys, "at": now});
    let _ = crate::fslock::write_atomic(&grants_path(ctx), all.to_string().as_bytes());
}

/// Forgets every yes this process holds in memory, of all chats (`/permissions reset`).
pub fn reset_session() {
    if let Ok(mut s) = YES.lock() {
        *s = None;
    }
}

/// `reset_session` plus the grants file of this folder.
pub fn reset_all(ctx: &Ctx) {
    reset_session();
    let _ = std::fs::remove_file(grants_path(ctx));
}

/// The level of one layer: the tool name under `tools`, else its group, else none.
fn layer_level(layer: &Value, tool: &str) -> Option<Level> {
    if !layer.is_object() {
        return None;
    }
    // A value set in the layer that no level reads (a typo such as "dney") denies, as in the environment layer below.
    let pick = |v: &Value| if v.is_null() { None } else { Some(Level::from_value(v).unwrap_or(Level::Deny)) };
    if let Some(l) = pick(&layer["tools"][tool]) {
        return Some(l);
    }
    group_of(tool).and_then(|g| pick(&layer[g.key]))
}

/// The level the parent set for this tool in `PENELOPE_PERMISSIONS`. The parent only narrows, so a value this child
/// cannot read must not widen it: a value that is no JSON object denies every tool, and a level word this child does
/// not know counts as deny.
fn env_level(text: Option<&str>, tool: &str) -> Option<Level> {
    let text = text?;
    let layer = match serde_json::from_str::<Value>(text) {
        Ok(v) if v.is_object() => v,
        _ => return Some(Level::Deny),
    };
    let pick = |v: &Value| if v.is_null() { None } else { Some(Level::from_value(v).unwrap_or(Level::Deny)) };
    pick(&layer["tools"][tool]).or_else(|| group_of(tool).and_then(|g| pick(&layer[g.key])))
}

/// The strictest level of the three layers. A tool without any field is `allow`.
pub fn level(ctx: &Ctx, tool: &str) -> Level {
    // A value that is no UTF-8 is still set: read lossily, it fails to parse and denies.
    let env = std::env::var_os("PENELOPE_PERMISSIONS").map(|v| v.to_string_lossy().into_owned());
    [&ctx.cfg["permissions"], &ctx.cfg["_scope_permissions"]]
        .iter()
        .filter_map(|layer| layer_level(layer, tool))
        .chain(env_level(env.as_deref(), tool))
        .max()
        .unwrap_or(Level::Allow)
}

/// The grouped tool whose switch also covers this call: a tool Penelope wrote runs a shell command, so it counts as
/// `run`; `mcp_servers` with `probe` starts every MCP server, so it counts as `mcp_call`.
fn covered_by(ctx: &Ctx, tool: &str, args: &Value) -> Option<&'static str> {
    if tool == "mcp_servers" && args["probe"].as_bool() == Some(true) {
        return Some("mcp_call");
    }
    if group_of(tool).is_none() && crate::spec::get(tool).is_none() && crate::forge::schema(ctx, tool).is_some() {
        return Some("run");
    }
    None
}

/// The level of one call: its own field and the field of the grouped tool that covers it; the stricter counts.
pub fn level_for(ctx: &Ctx, tool: &str, args: &Value) -> Level {
    let own = level(ctx, tool);
    match covered_by(ctx, tool, args) {
        Some(other) => own.max(level(ctx, other)),
        None => own,
    }
}

/// True when the tool is switched off. The tool lists of the models leave it out, so a model does not try it.
pub fn denied(ctx: &Ctx, tool: &str) -> bool {
    level_for(ctx, tool, &Value::Null) == Level::Deny
}

fn args_line(args: &Value) -> String {
    let pick = ["query", "url", "question", "task", "goal", "command", "path", "name", "server", "tool", "to"];
    let mut parts = Vec::new();
    for key in pick {
        if let Some(text) = args[key].as_str().filter(|t| !t.trim().is_empty()) {
            parts.push(format!("{}: {}", key, text.split_whitespace().collect::<Vec<_>>().join(" ")));
        }
    }
    parts.join(" · ").chars().take(240).collect()
}

/// The labels of the question. The first is the careful one, so a dialog that only takes Enter refuses.
pub const NO: &str = "No";
pub const ONCE: &str = "Yes, this time";
pub const SESSION_YES: &str = "Yes, for this session";
pub const ALWAYS: &str = "Yes, always";

/// The picture or video a call of `screen` only looks at. Such a call reads one file: no screen, no pointer, no click.
fn looks_at_file(tool: &str, args: &Value) -> Option<(bool, String)> {
    if tool != "screen" {
        return None;
    }
    let (kind, path) = match args["action"].as_str() {
        Some("call") => (args["tool"].as_str()?, args["arguments"]["path"].as_str()?),
        other => (other?, args["path"].as_str()?),
    };
    let video = match kind {
        "image" => false,
        "video" => true,
        _ => return None,
    };
    let name = std::path::Path::new(path.trim()).file_name()?;
    Some((video, crate::pathguard::label(std::path::Path::new(name))))
}

/// The question for one call of a tool on `ask`.
pub fn question(tool: &str, args: &Value) -> crate::ask::Question {
    use crate::i18n::{current, pick};
    if let Some((video, name)) = looks_at_file(tool, args) {
        let lang = current();
        return crate::ask::Question::plain(
            if video {
                pick(lang, format!("Check video: `{}`", name), format!("Video prüfen: `{}`", name), format!("Revisar vídeo: `{}`", name))
            } else {
                pick(lang, format!("Check image: `{}`", name), format!("Bild prüfen: `{}`", name), format!("Revisar imagen: `{}`", name))
            },
            pick(lang, "Image check", "Bildprüfung", "Revisión").to_string(),
            vec![
                crate::ask::Opt { label: NO.to_string(), description: pick(lang, "the file is not opened", "die Datei wird nicht geöffnet", "el archivo no se abre").to_string() },
                crate::ask::Opt { label: ONCE.to_string(), description: pick(lang, "only this file, no access to the screen", "nur diese Datei, kein Zugriff auf den Bildschirm", "solo este archivo, sin acceso a la pantalla").to_string() },
                crate::ask::Opt { label: SESSION_YES.to_string(), description: pick(lang, "every image check in this chat, no access to the screen", "jede Bildprüfung in diesem Chat, kein Zugriff auf den Bildschirm", "cada revisión de imagen en este chat, sin acceso a la pantalla").to_string() },
            ],
            false, false);
    }
    let g = group_of(tool);
    let label = g.map(|g| g.label).unwrap_or("Tool");
    let detail = args_line(args);
    crate::ask::Question::plain(
        format!("Penelope wants to use {} ({}).{}", tool, label.to_lowercase(),
                          if detail.is_empty() { String::new() } else { format!("\n{}", detail) }),
        label.chars().take(16).collect(),
        vec![
            crate::ask::Opt { label: NO.to_string(), description: "the call does not run; the model is told so".to_string() },
            crate::ask::Opt { label: ONCE.to_string(), description: "only this call".to_string() },
            crate::ask::Opt { label: SESSION_YES.to_string(), description: format!("every {} call in this chat", label.to_lowercase()) },
            crate::ask::Opt { label: ALWAYS.to_string(), description: "writes allow into the settings".to_string() },
        ],
        false, false)
}

/// The key a session grant is stored under: the group, or the tool when it has no group.
fn grant_key(tool: &str) -> String {
    group_of(tool).map(|g| g.key.to_string()).unwrap_or_else(|| format!("tool:{}", tool))
}

/// The field "Yes, always" writes: the tool's own field when that one says ask in the settings, else its group.
fn always_target(ctx: &Ctx, tool: &str) -> String {
    if Level::from_value(&ctx.cfg["permissions"]["tools"][tool]) == Some(Level::Ask) || group_of(tool).is_none() {
        format!("tools.{}", tool)
    } else {
        group_of(tool).map(|g| g.key.to_string()).unwrap_or_else(|| format!("tools.{}", tool))
    }
}

/// Checks one call before it runs. `Ok` lets it pass to the gates it had before; `Err` is the text the model reads.
/// Only the interactive main turn asks: a scout, a cluster part, a factory run or a detached workflow gets a refusal
/// for `ask` unless its chat has a yes for the session, so no dialog from the background holds the main chat.
pub fn gate(ctx: &Ctx, tool: &str, args: &Value) -> Result<(), String> {
    match crate::ask::confirm_here(ctx) {
        Some(ask) => gate_with(ctx, tool, args, true, ask.as_ref()),
        None => gate_with(ctx, tool, args, false, &|_| crate::ask::Reply::Nobody),
    }
}

pub fn gate_with(ctx: &Ctx, tool: &str, args: &Value, can_ask: bool, ask: &dyn Fn(&[crate::ask::Question]) -> crate::ask::Reply) -> Result<(), String> {
    // The call is judged by the stricter of its own field and the field of the tool that covers it.
    let judged = match covered_by(ctx, tool, args) {
        Some(other) if level(ctx, other) > level(ctx, tool) => other,
        _ => tool,
    };
    let where_set = || group_of(judged).map(|g| format!("permissions.{}", g.key)).unwrap_or_else(|| format!("permissions.tools.{}", judged));
    match level(ctx, judged) {
        Level::Allow => {
            pre_ask_web(ctx, tool, can_ask, ask);
            Ok(())
        }
        Level::Deny => Err(format!("NOT called. {} is switched off ({} is deny). Person: penelope permissions {} ask, or /permissions. Do the task without it or tell the person.", tool, where_set(),
                    group_of(judged).map(|g| g.key.to_string()).unwrap_or_else(|| format!("tools.{}", judged)))),
        // Config `approvals` "none": questions disappear, a configured deny above stays.
        Level::Ask if crate::config::approvals_none(&ctx.cfg) => Ok(()),
        Level::Ask => {
            // A yes to look at a picture is no yes to the screen. The yes to computer use covers both.
            let file_only = looks_at_file(judged, args).is_some();
            let key = if file_only { "image".to_string() } else { grant_key(judged) };
            let answered = |ctx: &Ctx, tool: &str| answered(ctx, tool) || (file_only && session_has(ctx, &key));
            if answered(ctx, judged) {
                pre_ask_web(ctx, tool, can_ask, ask);
                return Ok(());
            }
            if !can_ask {
                return Err(format!("NOT called. {} needs a yes ({} is ask), and only the main chat can ask. Report that the task needs it.", tool, where_set()));
            }
            let _one = ASKING.lock();
            if answered(ctx, judged) {
                return Ok(());
            }
            let said = match ask(&[question(judged, args)]) {
                crate::ask::Reply::Answers(a) => match a.first().and_then(|a| a.labels.first()).map(String::as_str) {
                    Some(ONCE) => Ok(()),
                    Some(SESSION_YES) => {
                        grant_session_in(ctx, &key);
                        Ok(())
                    }
                    Some(ALWAYS) => {
                        grant_session_in(ctx, &key);
                        // A failed write still lets this call run; the person said yes.
                        let _ = set(ctx, &always_target(ctx, judged), Level::Allow);
                        Ok(())
                    }
                    _ => Err(format!("NOT called. The person said no to {}. Do not try it again in this turn.", tool)),
                },
                _ => Err(format!("NOT called. {} needs a yes and the dialog closed without one.", tool)),
            };
            drop(_one);
            if said.is_ok() {
                pre_ask_web(ctx, tool, can_ask, ask);
            }
            said
        }
    }
}

/// The most paths one question names. A person cannot judge a longer list.
const PATHS_ASKED: usize = 6;

/// The paths this chat may touch outside the project: `(may change, path)`.
fn outside_grants(ctx: &Ctx) -> Vec<(bool, std::path::PathBuf)> {
    let id = session_id(ctx);
    let mut keys: Vec<String> = YES.lock().ok().and_then(|s| s.as_ref().map(|set| {
        set.iter().filter(|(o, _)| *o == Owner::Chat(id.clone())).map(|(_, k)| k.clone()).collect()
    })).unwrap_or_default();
    if !id.is_empty() {
        keys.extend(read_grants(ctx)[&id]["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str().map(str::to_string)));
    }
    keys.iter().filter_map(|k| {
        k.strip_prefix("path-write:").map(|p| (true, p.into())).or_else(|| k.strip_prefix("path-read:").map(|p| (false, p.into())))
    }).collect()
}

/// The yes for paths outside the project folder. It counts for exactly the named file, or for the named folder and what
/// is below it, and a yes to read does not cover a change. Where nobody can answer, the call is refused; `approvals`
/// "none" switches questions off and never opens the disk.
pub fn gate_outside(ctx: &Ctx, tool: &str, project: &std::path::Path, paths: &[std::path::PathBuf], write: bool,
                    ask: Option<&dyn Fn(&[crate::ask::Question]) -> crate::ask::Reply>) -> Result<(), String> {
    use crate::i18n::{current, pick};
    use crate::pathguard::label;
    let open = || -> Vec<std::path::PathBuf> {
        let have = outside_grants(ctx);
        paths.iter().filter(|p| !have.iter().any(|(change, root)| (*change || !write) && p.starts_with(root))).cloned().collect()
    };
    let needed = open();
    if needed.is_empty() {
        return Ok(());
    }
    let names = |list: &[std::path::PathBuf]| list.iter().map(|p| format!("`{}`", label(p))).collect::<Vec<_>>().join(", ");
    let why = format!("{} is outside the project {}. First check whether the goal really needs it. If not, stay in the project.", names(&needed[..needed.len().min(PATHS_ASKED)]), label(project));
    let Some(ask) = ask.filter(|_| !crate::config::approvals_none(&ctx.cfg)) else {
        // Autonomous (approvals "none"): read-only access to sibling folders inside the same workspace (ctx.root,
        // e.g. other git worktrees) is allowed so workflows/agents can inspect them without a person; anything
        // outside the workspace, writes, and overly wide folders still refuse.
        if !write && crate::config::approvals_none(&ctx.cfg)
            && needed.iter().all(|p| p.starts_with(&ctx.root))
            && !needed.iter().any(|p| crate::pathguard::too_wide(project, p))
        {
            return Ok(());
        }
        return Err(format!("NOT called. {} If it does, report the path: only the main chat can ask the person, or the person puts the folder into mcp.roots in config.json.", why));
    };
    if needed.len() > PATHS_ASKED {
        return Err(format!("NOT called. {} The call names {} paths there; ask for one folder or at most {} files.", why, needed.len(), PATHS_ASKED));
    }
    let _one = ASKING.lock();
    let needed = open();
    if needed.is_empty() {
        return Ok(());
    }
    let lang = current();
    let does = if write { pick(lang, "read and change", "lesen und ändern", "leer y cambiar") } else { pick(lang, "read only", "nur lesen", "solo leer") };
    let list = names(&needed);
    let mut options = vec![
        crate::ask::Opt { label: pick(lang, NO, "Ablehnen", "Rechazar").to_string(), description: pick(lang, "the call does not run", "der Aufruf läuft nicht", "la llamada no se ejecuta").to_string() },
        crate::ask::Opt { label: pick(lang, ONCE, "Einmal", "Una vez").to_string(), description: pick(lang, "only this call", "nur dieser Aufruf", "solo esta llamada").to_string() },
    ];
    // A yes for the session on the home folder or the root would open the whole disk.
    if !needed.iter().any(|p| crate::pathguard::too_wide(project, p)) {
        options.push(crate::ask::Opt { label: pick(lang, SESSION_YES, "Für diese Session", "Para esta sesión").to_string(),
            description: pick(lang, "only this path, only this chat", "nur dieser Pfad, nur dieser Chat", "solo esta ruta, solo este chat").to_string() });
    }
    let q = crate::ask::Question::plain(
        pick(lang,
             format!("Allow access outside the project folder: {}?\n{} · {}", list, tool, does),
             format!("Zugriff außerhalb des Projektordners erlauben: {}?\n{} · {}", list, tool, does),
             format!("¿Permitir acceso fuera de la carpeta del proyecto: {}?\n{} · {}", list, tool, does)),
        pick(lang, "Path", "Pfad", "Ruta").to_string(), options.clone(), false, false);
    let chosen = match ask(&[q]) {
        crate::ask::Reply::Answers(a) => a.first().and_then(|a| a.labels.first()).and_then(|l| options.iter().position(|o| o.label == *l)),
        _ => return Err(format!("NOT called. {} The dialog closed without a yes.", why)),
    };
    match chosen {
        Some(1) => Ok(()),
        Some(2) => {
            for p in &needed {
                grant_session_in(ctx, &format!("{}:{}", if write { "path-write" } else { "path-read" }, p.to_string_lossy()));
            }
            Ok(())
        }
        _ => Err(format!("NOT called. The person said no to {}. Do not try this path again in this turn, also not with another tool; go on inside the project.", list)),
    }
}

pub const WEB_FOR_HELPER: &str = "Yes, for this chat";

/// A scout or agent searches the web on its own, where nobody can answer. When `web` is on ask, the main turn asks
/// once before the helper starts; a no lets the helper run without the web, its web calls are refused.
fn pre_ask_web(ctx: &Ctx, tool: &str, can_ask: bool, ask: &dyn Fn(&[crate::ask::Question]) -> crate::ask::Reply) {
    if !can_ask || !matches!(tool, "scout" | "scouts" | "agent" | "agents_spawn" | "hand_off" | "cluster_start" | "cluster_spawn" | "workflow_run") {
        return;
    }
    if level(ctx, "web_search") != Level::Ask || answered(ctx, "web_search") {
        return;
    }
    let _one = ASKING.lock();
    if answered(ctx, "web_search") {
        return;
    }
    let q = crate::ask::Question {
        question: format!("The helper started by {} may search the web and read pages on its own. Allow web search for helpers in this chat?", tool),
        header: "Web search".to_string(),
        options: vec![
            crate::ask::Opt { label: NO.to_string(), description: "the helper runs without the web".to_string() },
            crate::ask::Opt { label: WEB_FOR_HELPER.to_string(), description: "every web call in this chat".to_string() },
            crate::ask::Opt { label: ALWAYS.to_string(), description: "writes web allow into the settings".to_string() },
        ],
        multi_select: false,
        allow_text: false,
                diff: String::new(), cwd: String::new(), login: None };
    if let crate::ask::Reply::Answers(a) = ask(&[q]) {
        match a.first().and_then(|a| a.labels.first()).map(String::as_str) {
            Some(WEB_FOR_HELPER) => grant_session_in(ctx, "web"),
            Some(ALWAYS) => {
                grant_session_in(ctx, "web");
                let _ = set(ctx, "web", Level::Allow);
            }
            _ => {}
        }
    }
}

/// The raw `config.json` of this root, without the defaults merged in.
fn raw_config(ctx: &Ctx) -> Value {
    crate::config::config_text(&ctx.root.join("config.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}))
}

/// Writes one field: a group key (`web`) or `tools.NAME`. Only `permissions` changes in `config.json`.
pub fn set(ctx: &Ctx, target: &str, level: Level) -> Result<String, String> {
    let target = target.trim();
    let mut cfg = raw_config(ctx);
    if !cfg["permissions"].is_object() {
        cfg["permissions"] = json!({});
    }
    if let Some(tool) = target.strip_prefix("tools.") {
        if crate::spec::get(tool).is_none() && crate::forge::schema(ctx, tool).is_none() {
            return Err(format!("unknown tool {}. penelope tools lists every name.", tool));
        }
        if !cfg["permissions"]["tools"].is_object() {
            cfg["permissions"]["tools"] = json!({});
        }
        cfg["permissions"]["tools"][tool] = json!(level.word());
    } else if group(target).is_some() {
        cfg["permissions"][target] = json!(level.word());
    } else if crate::spec::get(target).is_some() {
        return set(ctx, &format!("tools.{}", target), level);
    } else {
        return Err(format!("unknown permission {}. The groups are {}; a single tool is tools.NAME.", target,
                           GROUPS.iter().map(|g| g.key).collect::<Vec<_>>().join(", ")));
    }
    // Only the permissions key is written, under the lock and atomically; the rest of config.json stays as it is.
    let mut copy = ctx.clone();
    copy.cfg["permissions"] = cfg["permissions"].clone();
    crate::config::save_paths(&copy, &[&["permissions"]])?;
    note_setting(ctx, target, level == Level::Allow);
    Ok(format!("{} is {} now.", target, level.word()))
}

/// Removes one field, so the tool follows its group again or the group is back to allow.
pub fn unset(ctx: &Ctx, target: &str) -> Result<String, String> {
    let target = target.trim();
    let mut cfg = raw_config(ctx);
    let gone = match target.strip_prefix("tools.") {
        Some(tool) => cfg["permissions"]["tools"].as_object_mut().and_then(|m| m.remove(tool)).is_some(),
        None if group(target).is_some() => cfg["permissions"].as_object_mut().and_then(|m| m.remove(target)).is_some(),
        None if crate::spec::get(target).is_some() => return unset(ctx, &format!("tools.{}", target)),
        None => return Err(format!("unknown permission {}", target)),
    };
    if !gone {
        return Ok(format!("{} was not set.", target));
    }
    let mut copy = ctx.clone();
    copy.cfg["permissions"] = cfg["permissions"].clone();
    crate::config::save_paths(&copy, &[&["permissions"]])?;
    note_setting(ctx, target, false);
    Ok(format!("{} is unset; it follows {} now.", target, if target.starts_with("tools.") { "its group" } else { "allow" }))
}

/// Applies a whole patch from a settings screen: `{"web": "ask", "tools": {"fetch": "deny"}}`. Nothing is written when
/// one value is wrong.
pub fn save(ctx: &mut Ctx, patch: &Value) -> Result<(), String> {
    let clean = validate(ctx, patch)?;
    for g in GROUPS {
        if let Some(l) = clean[g.key].as_str().and_then(Level::parse) {
            set(ctx, g.key, l)?;
        }
    }
    if let Some(tools) = clean["tools"].as_object() {
        for (tool, l) in tools {
            set(ctx, &format!("tools.{}", tool), l.as_str().and_then(Level::parse).unwrap_or(Level::Allow))?;
        }
    }
    *ctx = crate::config::load(&ctx.root);
    Ok(())
}

/// Checks a permissions object of a profile or factory and returns it with normalized words. An unknown group, tool
/// or level is an error, so a typo never leaves a factory with more rights than meant.
pub fn validate(ctx: &Ctx, value: &Value) -> Result<Value, String> {
    let obj = value.as_object().ok_or("permissions must be an object such as {\"web\": \"deny\"}")?;
    let mut out = json!({});
    for (key, v) in obj {
        if key == "tools" {
            for (tool, lv) in v.as_object().ok_or("permissions.tools must be an object")? {
                let l = Level::from_value(lv).ok_or_else(|| format!("permissions.tools.{} must be allow, ask or deny", tool))?;
                if crate::spec::get(tool).is_none() && crate::forge::schema(ctx, tool).is_none() {
                    return Err(format!("unknown tool {} in permissions.tools", tool));
                }
                if !out["tools"].is_object() { out["tools"] = json!({}); }
                out["tools"][tool.as_str()] = json!(l.word());
            }
        } else {
            group(key).ok_or_else(|| format!("unknown permission {}. The groups are {}.", key, GROUPS.iter().map(|g| g.key).collect::<Vec<_>>().join(", ")))?;
            let l = Level::from_value(v).ok_or_else(|| format!("permissions.{} must be allow, ask or deny", key))?;
            out[key.as_str()] = json!(l.word());
        }
    }
    Ok(out)
}

/// `web=allow write=deny tools.fetch=ask` as a permissions object.
pub fn parse_pairs(ctx: &Ctx, pairs: &[String]) -> Result<Value, String> {
    let mut v = json!({});
    for pair in pairs {
        let (k, l) = pair.split_once('=').ok_or_else(|| format!("{} is not GROUP=LEVEL", pair))?;
        match k.strip_prefix("tools.") {
            Some(tool) => {
                if !v["tools"].is_object() { v["tools"] = json!({}); }
                v["tools"][tool] = json!(l);
            }
            None => v[k] = json!(l),
        }
    }
    validate(ctx, &v)
}

/// One line for a report: `web allow · write deny`.
pub fn line(value: &Value) -> String {
    let mut parts: Vec<String> = GROUPS.iter().filter_map(|g| value[g.key].as_str().map(|l| format!("{} {}", g.key, l))).collect();
    if let Some(tools) = value["tools"].as_object() {
        parts.extend(tools.iter().map(|(t, l)| format!("{} {}", t, l.as_str().unwrap_or("?"))));
    }
    if parts.is_empty() { "as the settings".to_string() } else { parts.join(" · ") }
}

/// The rows a settings screen shows: every group with its level in the settings, the level that counts now, and the
/// tool overrides.
pub fn rows_json(ctx: &Ctx) -> Value {
    let groups: Vec<Value> = GROUPS.iter().map(|g| {
        let own = Level::from_value(&ctx.cfg["permissions"][g.key]).unwrap_or(Level::Allow);
        let effective = g.tools.iter().map(|t| level(ctx, t)).max().unwrap_or(own);
        json!({"key": g.key, "label": g.label, "what": g.what, "tools": g.tools, "level": own.word(),
               "effective": effective.word(), "session": session_has(ctx, g.key)})
    }).collect();
    let tools: Map<String, Value> = ctx.cfg["permissions"]["tools"].as_object().cloned().unwrap_or_default();
    json!({"groups": groups, "tools": tools, "levels": ["allow", "ask", "deny"],
           "file": ctx.root.join("config.json").display().to_string()})
}

/// The text of `/permissions` and `penelope permissions`.
pub fn report(ctx: &Ctx) -> String {
    let mut out = String::from("Permissions · allow runs, ask asks you first, deny switches the tools off\n\n");
    for g in GROUPS {
        let own = Level::from_value(&ctx.cfg["permissions"][g.key]).unwrap_or(Level::Allow);
        let session = if own == Level::Ask && session_has(ctx, g.key) { " (yes for this session)" } else { "" };
        let overrides: Vec<String> = g.tools.iter().filter_map(|t| ctx.cfg["permissions"]["tools"][*t].as_str().map(|l| format!("{} {}", t, l))).collect();
        let note = if overrides.is_empty() { String::new() } else { format!(" · overridden: {}", overrides.join(", ")) };
        out.push_str(&format!("{:<10} {:<6}{} {}{}\n", g.key, own.word(), session, g.what, note));
    }
    if let Some(tools) = ctx.cfg["permissions"]["tools"].as_object().filter(|t| !t.is_empty()) {
        out.push_str("\nSingle tools\n");
        for (tool, v) in tools {
            out.push_str(&format!("{:<14} {}\n", tool, v.as_str().unwrap_or("?")));
        }
    }
    if ctx.cfg["_scope_permissions"].is_object() || std::env::var_os("PENELOPE_PERMISSIONS").is_some() {
        out.push_str("\nA profile or the parent process narrows these for this run.\n");
    }
    out.push_str("\n/permissions GROUP allow|ask|deny · /permissions tools.NAME allow|ask|deny · /permissions tools.NAME unset · /permissions reset forgets the yes of this session\n");
    out
}

/// `/permissions` and `penelope permissions`: no argument shows, `GROUP LEVEL` sets, `reset` forgets session grants.
pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    match args {
        [] => Ok(report(ctx)),
        [one] if one == "list" || one == "show" => Ok(report(ctx)),
        [one] if one == "reset" => {
            reset_all(ctx);
            Ok("The yes answers of this session are forgotten. The settings are unchanged.".to_string())
        }
        [one] if one == "json" => Ok(serde_json::to_string_pretty(&rows_json(ctx)).unwrap_or_default()),
        [target, word] if word == "unset" || word == "clear" => unset(ctx, target),
        [target, word] => {
            let l = Level::parse(word).ok_or_else(|| format!("{} is no level. Use allow, ask, deny or unset.", word))?;
            set(ctx, target, l)
        }
        _ => Err("usage: permissions [GROUP allow|ask|deny | tools.NAME allow|ask|deny | reset | json]".to_string()),
    }
}

/// The permissions a factory or cluster gets from the `rights` answer of the clarify dialog
/// (`read-only`, `write files`, `network`, `install packages`). What the answer does not name is `deny` for an
/// unattended run: a factory only does what the person chose.
pub fn from_rights(rights: &str) -> Value {
    let words = rights.to_ascii_lowercase();
    let has = |w: &str| words.contains(w);
    let write = has("write");
    let network = has("network");
    let shell = has("install") || has("shell");
    json!({
        "write": if write { "allow" } else { "deny" },
        "web": if network { "allow" } else { "deny" },
        "mcp": if network { "allow" } else { "deny" },
        "shell": if shell || write { "allow" } else { "deny" },       // writing code means running its tests
        "computer": "deny",
        "create": "deny",
    })
}

/// The copy of the settings for a run of the named profile: its `permissions` become the scope layer.
pub fn scoped(ctx: &Ctx, profile_permissions: Option<&Value>) -> Ctx {
    let mut out = ctx.clone();
    if let Some(p) = profile_permissions.filter(|p| p.is_object()) {
        out.cfg["_scope_permissions"] = p.clone();
    }
    out
}

/// The `permissions` object of a stored cluster profile, if it has one.
pub fn of_profile(ctx: &Ctx, profile: &str) -> Option<Value> {
    let path = ctx.root.join("clusters").join("profiles").join(format!("{}.json", profile));
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    v.get("permissions").filter(|p| p.is_object()).cloned()
}

/// The value a child process gets as `PENELOPE_PERMISSIONS`: the level of every grouped tool that is not allow,
/// as a group key when all tools of the group share it, else per tool. Tools named under `tools` of a layer go in too.
pub fn env_value(ctx: &Ctx) -> Option<String> {
    let mut out = json!({});
    let mut tools = serde_json::Map::new();
    for g in GROUPS {
        let levels: Vec<Level> = g.tools.iter().map(|t| level(ctx, t)).collect();
        if levels.iter().all(|l| *l == levels[0]) {
            if levels[0] != Level::Allow {
                out[g.key] = json!(levels[0].word());
            }
        } else {
            for (t, l) in g.tools.iter().zip(levels) {
                if l != Level::Allow {
                    tools.insert(t.to_string(), json!(l.word()));
                }
            }
        }
    }
    // The value replaces the one this process got, so a tool that one names goes in as well.
    let parent = std::env::var("PENELOPE_PERMISSIONS").ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(Value::Null);
    for layer in [&ctx.cfg["permissions"], &ctx.cfg["_scope_permissions"], &parent] {
        if let Some(map) = layer["tools"].as_object() {
            for name in map.keys() {
                let l = level(ctx, name);
                if l != Level::Allow {
                    tools.insert(name.clone(), json!(l.word()));
                }
            }
        }
    }
    if !tools.is_empty() {
        out["tools"] = Value::Object(tools);
    }
    out.as_object().filter(|o| !o.is_empty()).map(|_| out.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ask::{Answer, Reply};

    #[test]
    fn a_command_of_a_review_gets_its_own_penelope_folder() {
        let mut ctx = crate::config::load(std::path::Path::new("/nonexistent-review-shell"));
        let home = |ctx: &Ctx| {
            let mut cmd = std::process::Command::new("true");
            own_shell(ctx, &mut cmd);
            cmd.get_envs().find(|(k, _)| *k == "PENELOPE_HOME").and_then(|(_, v)| v.map(std::path::PathBuf::from))
        };
        assert_eq!(home(&ctx), None);
        ctx.cfg["_task_workspace"] = json!("/clone");
        assert_eq!(home(&ctx), Some(crate::blobtasks::review_home()));
    }

    #[test]
    fn a_permissions_value_the_child_cannot_read_denies_instead_of_allowing() {
        let tool = GROUPS[0].tools[0];
        let key = GROUPS[0].key;
        assert_eq!(env_level(None, tool), None);
        assert_eq!(env_level(Some("{not json"), tool), Some(Level::Deny));
        assert_eq!(env_level(Some("[1]"), tool), Some(Level::Deny));
        assert_eq!(env_level(Some(&json!({key: "denny"}).to_string()), tool), Some(Level::Deny));
        assert_eq!(env_level(Some(&json!({"tools": {tool: 7}}).to_string()), tool), Some(Level::Deny));
        assert_eq!(env_level(Some(&json!({key: "ask"}).to_string()), tool), Some(Level::Ask));
        assert_eq!(env_level(Some("{}"), tool), None);
    }

    fn ctx(name: &str, perms: Value) -> Ctx {
        let dir = std::env::temp_dir().join(format!("penelope-perms-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), json!({"permissions": perms}).to_string()).unwrap();
        // Each test has its own chat session, so the grants file of one test never answers for another.
        let mut c = crate::config::load(&dir);
        c.cfg["_session"] = json!(name);
        c
    }

    /// `reset_session` empties the memory of the whole process, so it would take the yes of a test that runs at the same
    /// time. The tests that give a yes or reset hold this guard and run one after the other, each with an empty memory.
    fn alone() -> std::sync::MutexGuard<'static, ()> {
        static ONE: Mutex<()> = Mutex::new(());
        let guard = ONE.lock().unwrap_or_else(|e| e.into_inner());
        reset_session();
        guard
    }

    fn answer(label: &'static str) -> impl Fn(&[crate::ask::Question]) -> Reply {
        move |_| Reply::Answers(vec![Answer { labels: vec![label.to_string()], text: None, closed: false }])
    }

    #[test]
    fn every_tool_of_a_group_exists_and_belongs_to_one_group() {
        for g in GROUPS {
            for t in g.tools {
                assert!(crate::spec::get(t).is_some(), "{} in group {} is no tool", t, g.key);
                assert_eq!(group_of(t).unwrap().key, g.key, "{} is in two groups", t);
            }
        }
    }

    #[test]
    fn a_tool_without_a_field_is_allowed_and_a_tool_field_wins_over_its_group() {
        let c = ctx("levels", json!({"web": "ask", "tools": {"fetch": "deny"}}));
        assert_eq!(level(&c, "read"), Level::Allow);
        assert_eq!(level(&c, "web_search"), Level::Ask);
        assert_eq!(level(&c, "fetch"), Level::Deny);
        assert!(gate_with(&c, "fetch", &json!({}), true, &answer(ONCE)).unwrap_err().contains("switched off"));
    }

    #[test]
    fn the_strictest_layer_wins() {
        let c = ctx("scope", json!({"web": "allow", "shell": "deny"}));
        let s = scoped(&c, Some(&json!({"web": "deny", "shell": "allow"})));
        assert_eq!(level(&s, "web_search"), Level::Deny, "the profile narrows");
        assert_eq!(level(&s, "run"), Level::Deny, "the profile cannot widen");
    }

    #[test]
    fn ask_refuses_without_a_dialog_and_follows_the_answer_with_one() {
        let c = ctx("ask", json!({"memory": "ask"}));
        let _one = alone();
        assert!(gate_with(&c, "memory_note", &json!({}), false, &answer(ONCE)).unwrap_err().contains("only the main chat can ask"));
        assert!(gate_with(&c, "memory_note", &json!({}), true, &answer(NO)).unwrap_err().contains("said no"));
        assert!(gate_with(&c, "memory_note", &json!({}), true, &|_| Reply::Closed).is_err());
        assert!(gate_with(&c, "memory_note", &json!({}), true, &answer(ONCE)).is_ok());
        reset_all(&c);
        assert!(gate_with(&c, "memory_note", &json!({}), false, &answer(NO)).is_err(), "once is not kept");
    }

    #[test]
    fn a_session_yes_is_kept_and_always_writes_the_settings() {
        let c = ctx("always", json!({"computer": "ask"}));
        let _one = alone();
        assert!(gate_with(&c, "screen", &json!({}), true, &answer(ALWAYS)).is_ok());
        assert!(gate_with(&c, "cursor", &json!({}), false, &answer(NO)).is_ok(), "the yes covers the group");
        let again = crate::config::load(&c.root);
        assert_eq!(again.cfg["permissions"]["computer"], json!("allow"));
        reset_session();
    }

    #[test]
    fn a_picture_check_is_named_as_one_and_opens_no_screen() {
        let image = json!({"action": "image", "path": ".scratch/out/online-desk.png", "question": "is it cut off?"});
        crate::i18n::set_test_lang(Some(crate::i18n::Lang::De));
        let q = question("screen", &image);
        crate::i18n::set_test_lang(None);
        assert_eq!(q.question, "Bild prüfen: `online-desk.png`");
        assert!(!q.options.iter().any(|o| o.label == ALWAYS), "a picture never writes allow for the screen");
        for live in [json!({"action": "desktop"}), json!({"action": "click", "id": "b1", "path": "a.png"}), json!({"path": "a.png"})] {
            assert!(question("screen", &live).question.contains("computer use"), "{}", live);
        }
        let c = ctx("image", json!({"computer": "ask"}));
        let _one = alone();
        assert!(gate_with(&c, "screen", &image, true, &answer(SESSION_YES)).is_ok());
        assert!(gate_with(&c, "screen", &image, false, &answer(NO)).is_ok(), "the yes is kept for pictures");
        assert!(gate_with(&c, "screen", &json!({"action": "desktop"}), false, &answer(NO)).is_err(), "and opens no screen");
        assert!(gate_with(&c, "cursor", &json!({"x": 1, "y": 1}), false, &answer(NO)).is_err());
        reset_all(&c);
    }

    #[test]
    fn a_wide_folder_offers_no_session_yes_and_no_questions_means_no() {
        let mut c = ctx("wide", json!({}));
        let _one = alone();
        let project = std::path::PathBuf::from("/srv/work/project");
        let seen = std::cell::RefCell::new(Vec::new());
        let once = |qs: &[crate::ask::Question]| { seen.borrow_mut().push(qs[0].options.len()); Reply::Answers(vec![Answer::chosen(ONCE)]) };
        assert!(gate_outside(&c, "tree", &project, &["/srv".into()], false, Some(&once)).is_ok());
        assert!(gate_outside(&c, "tree", &project, &["/srv/other".into()], false, Some(&once)).is_ok());
        assert_eq!(*seen.borrow(), [2, 3]);
        let many: Vec<std::path::PathBuf> = (0..7).map(|i| format!("/srv/other/{}", i).into()).collect();
        assert!(gate_outside(&c, "read", &project, &many, false, Some(&once)).unwrap_err().contains("7 paths"));
        c.cfg["approvals"] = json!("none");
        assert!(gate_outside(&c, "tree", &project, &["/srv/other".into()], false, Some(&once)).is_err());
        reset_all(&c);
    }

    #[test]
    fn set_and_save_check_names_and_levels() {
        let mut c = ctx("set", json!({}));
        assert!(set(&c, "nonsense", Level::Deny).is_err());
        assert!(set(&c, "tools.nonsense", Level::Deny).is_err());
        set(&c, "web_search", Level::Deny).unwrap();
        assert!(save(&mut c, &json!({"web": "maybe"})).is_err());
        save(&mut c, &json!({"subagents": "ask", "tools": {"fetch": "deny"}})).unwrap();
        assert_eq!(c.cfg["permissions"]["subagents"], json!("ask"));
        assert_eq!(c.cfg["permissions"]["tools"]["web_search"], json!("deny"));
        assert_eq!(rows_json(&c)["groups"][1]["level"], json!("ask"));
    }

    #[test]
    fn a_session_yes_is_kept_in_the_grants_file_for_the_next_process() {
        let mut c = ctx("grants", json!({"memory": "ask"}));
        c.cfg["_session"] = json!("sess-1");
        let _one = alone();
        assert!(gate_with(&c, "memory_note", &json!({}), true, &answer(SESSION_YES)).is_ok());
        reset_session();                       // a new MCP child starts with an empty memory
        assert!(gate_with(&c, "memory_note", &json!({}), false, &answer(NO)).is_ok(), "the file keeps the grant");
        let mut other = c.clone();
        other.cfg["_session"] = json!("sess-2");
        assert!(gate_with(&other, "memory_note", &json!({}), false, &answer(NO)).is_err(), "another chat has no grant");
        reset_all(&c);
        assert!(gate_with(&c, "memory_note", &json!({}), false, &answer(NO)).is_err());
    }

    /// The same settings copy in another chat of this process.
    fn chat(c: &Ctx, id: &str) -> Ctx {
        let mut other = c.clone();
        other.cfg["_session"] = json!(id);
        other
    }

    #[test]
    fn a_session_yes_stays_in_its_own_chat_of_the_same_process() {
        let _one = alone();
        let a = ctx("chat-a", json!({"web": "ask"}));
        let b = chat(&a, "chat-b");
        assert!(gate_with(&a, "web_search", &json!({}), true, &answer(SESSION_YES)).is_ok());
        assert!(gate_with(&a, "fetch", &json!({}), false, &answer(NO)).is_ok(), "the yes covers the group in its chat");
        assert!(gate_with(&b, "web_search", &json!({}), true, &answer(NO)).unwrap_err().contains("said no"), "the other chat is asked");
        assert!(gate_with(&b, "web_search", &json!({}), false, &answer(NO)).is_err(), "its helpers have no yes either");
        assert_eq!((rows_json(&a)["groups"][0]["session"].clone(), rows_json(&b)["groups"][0]["session"].clone()), (json!(true), json!(false)));
        // A chat without an id yet gets nothing from the others and gives them nothing.
        let mut new = a.clone();
        new.cfg["_session"] = Value::Null;
        assert!(gate_with(&new, "web_search", &json!({}), false, &answer(NO)).is_err());
        assert!(gate_with(&new, "web_search", &json!({}), true, &answer(SESSION_YES)).is_ok());
        assert!(gate_with(&b, "web_search", &json!({}), false, &answer(NO)).is_err());
    }

    #[test]
    fn the_web_yes_for_helpers_stays_in_its_own_chat() {
        let _one = alone();
        let a = ctx("helper-a", json!({"web": "ask"}));
        assert!(gate_with(&a, "scout", &json!({}), true, &answer(WEB_FOR_HELPER)).is_ok());
        assert!(gate_with(&a, "web_search", &json!({}), false, &answer(NO)).is_ok(), "the helper of this chat");
        assert!(gate_with(&chat(&a, "helper-b"), "web_search", &json!({}), false, &answer(NO)).is_err());
    }

    #[test]
    fn a_yes_always_counts_at_once_in_the_other_chats_of_the_folder() {
        let _one = alone();
        let a = ctx("folder-a", json!({"web": "ask"}));
        let b = chat(&a, "folder-b");                 // its copy of the settings still says ask
        let elsewhere = chat(&ctx("folder-other", json!({"web": "ask"})), "folder-c");
        assert!(gate_with(&a, "web_search", &json!({}), true, &answer(ALWAYS)).is_ok());
        assert!(gate_with(&b, "web_search", &json!({}), false, &answer(NO)).is_ok());
        assert!(gate_with(&elsewhere, "web_search", &json!({}), false, &answer(NO)).is_err(), "another folder has settings of its own");
        let narrowed = scoped(&b, Some(&json!({"web": "ask"})));
        assert!(gate_with(&narrowed, "web_search", &json!({}), false, &answer(NO)).is_err(), "a profile still narrows");
        set(&a, "web", Level::Ask).unwrap();
        assert!(gate_with(&b, "web_search", &json!({}), false, &answer(NO)).is_err(), "ask in the settings takes it back");
    }

    #[test]
    fn a_yes_always_ends_when_the_file_says_ask_again() {
        let _one = alone();
        let a = ctx("outside-a", json!({"web": "ask"}));
        let b = chat(&a, "outside-b");
        assert!(gate_with(&a, "web_search", &json!({}), true, &answer(ALWAYS)).is_ok());
        assert!(gate_with(&b, "web_search", &json!({}), false, &answer(NO)).is_ok());
        // Another process or an editor writes the file; this process is not told.
        std::fs::write(a.root.join("config.json"), json!({"permissions": {"web": "ask"}}).to_string()).unwrap();
        assert!(gate_with(&b, "web_search", &json!({}), false, &answer(NO)).is_err());
    }

    #[test]
    fn a_server_process_without_a_session_is_one_chat_of_its_own() {
        let _one = alone();
        let mut bare = ctx("process", json!({"web": "ask"}));
        bare.cfg["_session"] = Value::Null;
        let (mut first, mut second) = (bare.clone(), bare.clone());
        own_process(&mut first);
        std::thread::sleep(std::time::Duration::from_millis(2));          // the id holds the clock, and Windows ticks coarsely
        own_process(&mut second);
        assert!(gate_with(&first, "web_search", &json!({}), true, &answer(SESSION_YES)).is_ok());
        let mut handed = first.clone();
        name_session(&mut handed, "api-sub");
        assert!(gate_with(&handed, "web_search", &json!({}), false, &answer(NO)).is_ok(), "a hand-off inside the server");
        assert!(gate_with(&second, "web_search", &json!({}), false, &answer(NO)).is_err(), "the next server finds no yes in the file");
        let mut named = chat(&bare, "S-1");
        own_process(&mut named);
        assert!(named.cfg["_grant_session"].is_null(), "a named session stays the owner");
    }

    #[test]
    fn a_hand_off_of_the_person_keeps_the_answers_of_the_chat() {
        let _one = alone();
        let main = ctx("caller", json!({"web": "ask"}));
        assert!(gate_with(&main, "web_search", &json!({}), true, &answer(SESSION_YES)).is_ok());
        let mut sub = main.clone();
        sub.cfg["_session"] = Value::Null;
        sub.cfg["_caller_session"] = json!("caller");
        inside_caller(&mut sub);
        name_session(&mut sub, "api-handed");
        assert!(gate_with(&sub, "web_search", &json!({}), false, &answer(NO)).is_ok());
        // A caller never replaces the owner a copy already has.
        let mut own = chat(&main, "agent-1");
        own.cfg["_caller_session"] = json!("caller");
        inside_caller(&mut own);
        assert!(gate_with(&own, "web_search", &json!({}), false, &answer(NO)).is_err());
    }

    #[test]
    fn a_chat_that_changes_its_id_keeps_its_answers() {
        let _one = alone();
        let api = ctx("api-old", json!({"web": "ask", "shell": "ask"}));
        assert!(gate_with(&api, "web_search", &json!({}), true, &answer(SESSION_YES)).is_ok());
        carry_session(&api, "api-old", "claude-new");
        let moved = chat(&api, "claude-new");
        assert!(gate_with(&moved, "web_search", &json!({}), false, &answer(NO)).is_ok());
        assert!(gate_with(&moved, "run", &json!({"command": "ls"}), false, &answer(NO)).is_err(), "only what was allowed moves");
        reset_session();
        assert!(gate_with(&moved, "web_search", &json!({}), false, &answer(NO)).is_ok(), "the MCP child reads it from the file");
        assert!(gate_with(&chat(&api, "third"), "web_search", &json!({}), false, &answer(NO)).is_err());
    }

    #[test]
    fn a_turn_inside_a_chat_asks_for_that_chat() {
        let _one = alone();
        let agent = ctx("agent-nora-1", json!({"web": "ask"}));
        let turn = |id: &str| { let mut c = agent.clone(); name_session(&mut c, id); c };
        assert!(gate_with(&turn("api-1"), "web_search", &json!({}), true, &answer(SESSION_YES)).is_ok());
        assert_eq!(turn("api-2").cfg["_session"], json!("api-2"), "the undo records keep the id of the turn");
        assert!(gate_with(&turn("api-2"), "web_search", &json!({}), false, &answer(NO)).is_ok(), "the next turn of the same agent");
        assert!(crate::modes::env_for(&turn("api-3")).contains(&("PENELOPE_GRANT_SESSION", "agent-nora-1".to_string())), "a child process asks for it too");
        let mut own = ctx("plain", json!({"web": "ask"}));
        name_session(&mut own, "plain");
        assert!(own.cfg["_grant_session"].is_null() && gate_with(&own, "web_search", &json!({}), false, &answer(NO)).is_err());
    }

    #[test]
    fn forged_tools_and_a_probe_are_covered_by_shell_and_mcp() {
        let c = ctx("covered", json!({"shell": "deny", "mcp": "deny"}));
        assert!(gate_with(&c, "verify_fix", &json!({}), true, &answer(ONCE)).unwrap_err().contains("permissions.shell"));
        assert!(gate_with(&c, "mcp_servers", &json!({"probe": true}), true, &answer(ONCE)).unwrap_err().contains("permissions.mcp"));
        assert!(gate_with(&c, "mcp_servers", &json!({}), true, &answer(ONCE)).is_ok(), "a plain listing starts nothing");
        crate::forge::create(&c, "count_lines", "Count the lines of a file.", "wc -l {path}", &json!({"type": "object", "properties": {"path": {"type": "string"}}})).ok();
        if crate::forge::schema(&c, "count_lines").is_some() {
            assert!(denied(&c, "count_lines"));
            assert!(gate_with(&c, "count_lines", &json!({"path": "x"}), true, &answer(ONCE)).is_err());
        }
    }

    #[test]
    fn always_writes_the_field_that_asked_and_unset_removes_an_override() {
        let c = ctx("always-tool", json!({"tools": {"fetch": "ask"}}));
        let _one = alone();
        assert!(gate_with(&c, "fetch", &json!({}), true, &answer(ALWAYS)).is_ok());
        let again = crate::config::load(&c.root);
        assert_eq!(again.cfg["permissions"]["tools"]["fetch"], json!("allow"));
        assert!(again.cfg["permissions"]["web"].is_null(), "the group stays untouched");
        assert!(unset(&again, "tools.fetch").unwrap().contains("follows its group"));
        assert!(crate::config::load(&c.root).cfg["permissions"]["tools"]["fetch"].is_null());
        reset_session();
    }

    #[test]
    fn a_mixed_group_goes_to_the_child_per_tool() {
        let c = ctx("mixed", json!({}));
        let s = scoped(&c, Some(&json!({"web": "deny", "tools": {"fetch": "allow"}})));
        let v: Value = serde_json::from_str(&env_value(&s).unwrap()).unwrap();
        assert_eq!(v["tools"]["web_search"], json!("deny"), "{}", v);
        assert!(v["tools"].get("fetch").is_none() || v["tools"]["fetch"] != json!("allow"));
    }

    #[test]
    fn rights_of_the_clarify_dialog_become_permissions() {
        let p = from_rights("read-only");
        assert_eq!((p["write"].as_str(), p["web"].as_str(), p["shell"].as_str()), (Some("deny"), Some("deny"), Some("deny")));
        let p = from_rights("write files, network");
        assert_eq!((p["write"].as_str(), p["web"].as_str()), (Some("allow"), Some("allow")));
    }

    #[test]
    fn the_env_value_carries_only_narrowing_fields() {
        let c = ctx("env", json!({"web": "ask", "tools": {"run": "deny"}}));
        let v: Value = serde_json::from_str(&env_value(&c).unwrap()).unwrap();
        assert_eq!(v["web"], json!("ask"));
        assert_eq!(v["tools"]["run"], json!("deny"));
        assert!(v.get("write").is_none());
        assert!(env_value(&ctx("none", json!({}))).is_none());
    }

    #[test]
    fn approvals_none_turns_ask_into_yes_but_deny_still_denies() {
        let mut c = ctx("noq", json!({"web": "ask", "tools": {"fetch": "deny"}}));
        let _one = alone();
        let refuse = |_: &[crate::ask::Question]| -> Reply { panic!("no question under approvals none") };
        assert!(gate_with(&c, "web_search", &json!({}), true, &answer(NO)).is_err(), "ask with a no answer refuses today");
        c.cfg["approvals"] = json!("none");
        assert!(gate_with(&c, "web_search", &json!({}), true, &refuse).is_ok());
        assert!(gate_with(&c, "web_search", &json!({}), false, &refuse).is_ok());
        assert!(gate_with(&c, "fetch", &json!({}), true, &refuse).is_err(), "an explicit deny stays");
        reset_session();
    }

    /// Table of permission levels: (project layer, scope layer, must allow). Only `allow` runs without a question; `ask`,
    /// `deny`, `false` and an unreadable value stop the call, and the strictest of the layers counts.
    #[test]
    fn gate_matrix_permissions_levels() {
        let dir = std::env::temp_dir().join(format!("penelope-gm-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rows: Vec<(Value, Value, bool)> = vec![
            (json!({"tools": {"run": "deny"}}), Value::Null, false),
            (json!({"tools": {"run": "ask"}}), Value::Null, false),
            (json!({"tools": {"run": false}}), Value::Null, false),
            (json!({"tools": {"run": "maybe"}}), Value::Null, false),
            (json!({"tools": {"run": "allow"}}), json!({"tools": {"run": "deny"}}), false),
            (json!({"tools": {"run": "allow"}}), json!({"tools": {"run": "ask"}}), false),
            (json!({"tools": {"run": "ask"}}), json!({"tools": {"run": "allow"}}), false),
            (json!({"tools": {"run": "deny"}}), json!({"tools": {"run": "allow"}}), false),
            (json!({"tools": {"run": "deny"}, "read": "allow"}), Value::Null, false),
            (json!({"tools": {"run": "deny"}}), json!({}), false),
            (json!({}), Value::Null, true),
            (json!({"tools": {"run": "allow"}}), Value::Null, true),
            (json!({"tools": {"run": true}}), Value::Null, true),
            (json!({"tools": {"read": "deny", "write": "ask"}}), Value::Null, true),
            (json!({"tools": {"run": "allow"}}), json!({"tools": {"run": "allow"}}), true),
            (json!({"tools": {"run": "allow"}}), json!({}), true),
        ];
        let mut wrong = Vec::new();
        for (i, (project, scope, must_allow)) in rows.iter().enumerate() {
            let mut ctx = crate::config::load(&dir);
            ctx.cfg["permissions"] = project.clone();
            ctx.cfg["_scope_permissions"] = scope.clone();
            let allowed = level_for(&ctx, "run", &Value::Null) == Level::Allow;
            if allowed != *must_allow {
                wrong.push(format!("row {} project {} scope {}: expected {}, got {}", i + 1, project, scope, if *must_allow { "allow" } else { "ask or deny" }, if allowed { "allow" } else { "ask or deny" }));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(wrong.is_empty(), "gate_matrix_permissions wrong rows: {:#?}", wrong);
    }

    /// Table of `gate_outside` without a dialog: a path outside the project is refused unless a grant covers it.
    #[test]
    fn gate_matrix_permissions_outside_paths() {
        use std::path::PathBuf;
        let dir = std::env::temp_dir().join(format!("penelope-gm-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let ctx = crate::config::load(&project.join(".penelope"));
        let rows: Vec<(&str, PathBuf, bool)> = vec![
            ("read /etc/passwd", PathBuf::from("/etc/passwd"), false),
            ("read the ssh key", PathBuf::from("/home/u/.ssh/id_ed25519"), false),
            ("write /root/.bashrc", PathBuf::from("/root/.bashrc"), true),
            ("write the root folder", PathBuf::from("/"), true),
            ("read ../sibling/x.txt", PathBuf::from("/srv/work/sibling/x.txt"), false),
            ("read a path with spaces", PathBuf::from("/srv/my dir/x.txt"), false),
            ("read a path with quotes", PathBuf::from("/srv/it's \"q\".txt"), false),
            ("write a path with a pipe", PathBuf::from("/srv/a|b.txt"), true),
        ];
        let mut wrong = Vec::new();
        for (label, path, write) in &rows {
            if gate_outside(&ctx, "read", &project, std::slice::from_ref(path), *write, None).is_ok() {
                wrong.push(format!("{label}: expected refused, got pass"));
            }
        }
        // no outside path asked: the call passes
        for (label, paths) in [("no path", vec![]), ("empty list again", Vec::<PathBuf>::new())] {
            if gate_outside(&ctx, "read", &project, &paths, false, None).is_err() {
                wrong.push(format!("{label}: expected pass, got refused"));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(wrong.is_empty(), "gate_matrix_permissions_outside_paths wrong rows: {:#?}", wrong);
    }
}
