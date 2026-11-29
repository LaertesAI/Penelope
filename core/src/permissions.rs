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
//! terminal interface and Penelope Desktop both show. "Yes, for this session" is kept in memory until the process ends;
//! "Yes, always" writes `allow` into `config.json`. Where nobody can answer (a factory timer, a headless run), `ask`
//! refuses the call, so a factory never waits for a person.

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
    Group { key: "subagents", label: "Subagents", what: "scouts, agents, hand-offs to another mode, clusters",
            tools: &["scout", "scouts", "agent", "hand_off", "cluster_start", "cluster_spawn", "cluster_respawn", "cluster_ask", "workflow_run"] },
    Group { key: "shell", label: "Shell commands", what: "run commands and background jobs",
            tools: &["run", "job_start"] },
    Group { key: "write", label: "File changes", what: "write, edit, unzip, undo, commit and pull requests",
            tools: &["write", "edit", "unzip", "undo", "git_commit", "pr_create"] },
    Group { key: "computer", label: "Computer use", what: "screen, pointer, clicks and the clipboard",
            tools: &["computer", "screen", "cursor", "clipboard"] },
    Group { key: "create", label: "New extensions", what: "new tools, skills, plugins, mods, factories, apps, workflows and cluster profiles",
            tools: &["tool_new", "skill_new", "plugin_new", "mod_new", "factory_new", "app_new", "cluster_profile", "workflow_new"] },
    Group { key: "mcp", label: "External MCP tools", what: "call tools of connected MCP servers and add new servers",
            tools: &["mcp_call", "mcp_install"] },
    Group { key: "memory", label: "Memory writes", what: "store and forget notes in the memory",
            tools: &["memory_note", "memory_forget"] },
];

pub fn group(key: &str) -> Option<&'static Group> {
    GROUPS.iter().find(|g| g.key == key)
}

pub fn group_of(tool: &str) -> Option<&'static Group> {
    GROUPS.iter().find(|g| g.tools.contains(&tool))
}

static SESSION: Mutex<Option<HashSet<String>>> = Mutex::new(None);
/// One question at a time: parallel scouts that hit the same `ask` wait for the first answer instead of opening
/// several dialogs.
static ASKING: Mutex<()> = Mutex::new(());

fn session_has(key: &str) -> bool {
    SESSION.lock().map(|s| s.as_ref().map(|set| set.contains(key)).unwrap_or(false)).unwrap_or(false)
}

/// Marks a group or tool as granted until the process ends.
pub fn grant_session(key: &str) {
    if let Ok(mut s) = SESSION.lock() {
        s.get_or_insert_with(HashSet::new).insert(key.to_string());
    }
}

/// Forgets every grant of this session (`/permissions reset`).
pub fn reset_session() {
    if let Ok(mut s) = SESSION.lock() {
        *s = None;
    }
}

/// The level of one layer: the tool name under `tools`, else its group, else none.
fn layer_level(layer: &Value, tool: &str) -> Option<Level> {
    if !layer.is_object() {
        return None;
    }
    if let Some(l) = Level::from_value(&layer["tools"][tool]) {
        return Some(l);
    }
    group_of(tool).and_then(|g| Level::from_value(&layer[g.key]))
}

fn env_layer() -> Value {
    std::env::var("PENELOPE_PERMISSIONS").ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

/// The strictest level of the three layers. A tool without any field is `allow`.
pub fn level(ctx: &Ctx, tool: &str) -> Level {
    [&ctx.cfg["permissions"], &ctx.cfg["_scope_permissions"], &env_layer()]
        .iter()
        .filter_map(|layer| layer_level(layer, tool))
        .max()
        .unwrap_or(Level::Allow)
}

/// True when the tool is switched off. The tool lists of the models leave it out, so a model does not try it.
pub fn denied(ctx: &Ctx, tool: &str) -> bool {
    level(ctx, tool) == Level::Deny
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

/// The question for one call of a tool on `ask`.
pub fn question(tool: &str, args: &Value) -> crate::ask::Question {
    let g = group_of(tool);
    let label = g.map(|g| g.label).unwrap_or("Tool");
    let detail = args_line(args);
    crate::ask::Question {
        question: format!("Penelope wants to use {} ({}).{}", tool, label.to_lowercase(),
                          if detail.is_empty() { String::new() } else { format!("\n{}", detail) }),
        header: label.chars().take(16).collect(),
        options: vec![
            crate::ask::Opt { label: NO.to_string(), description: "the call does not run; the model is told so".to_string() },
            crate::ask::Opt { label: ONCE.to_string(), description: "only this call".to_string() },
            crate::ask::Opt { label: SESSION_YES.to_string(), description: format!("every {} call until Penelope ends", label.to_lowercase()) },
            crate::ask::Opt { label: ALWAYS.to_string(), description: "writes allow into the settings".to_string() },
        ],
        multi_select: false,
        allow_text: false,
    }
}

/// The key a session grant is stored under: the group, or the tool when it has no group.
fn grant_key(tool: &str) -> String {
    group_of(tool).map(|g| g.key.to_string()).unwrap_or_else(|| format!("tool:{}", tool))
}

/// Checks one call before it runs. `Ok` lets it pass to the gates it had before; `Err` is the text the model reads.
pub fn gate(ctx: &Ctx, tool: &str, args: &Value) -> Result<(), String> {
    gate_with(ctx, tool, args, crate::ask::available(), &|qs| crate::ask::ask_confirm(qs, crate::ask::timeout_secs(ctx)))
}

pub fn gate_with(ctx: &Ctx, tool: &str, args: &Value, can_ask: bool, ask: &dyn Fn(&[crate::ask::Question]) -> crate::ask::Reply) -> Result<(), String> {
    let where_set = || group_of(tool).map(|g| format!("permissions.{}", g.key)).unwrap_or_else(|| format!("permissions.tools.{}", tool));
    match level(ctx, tool) {
        Level::Allow => Ok(()),
        Level::Deny => Err(format!("NOT called. {} is switched off ({} is deny). Do the task without it or tell the person; /permissions changes it.", tool, where_set())),
        Level::Ask => {
            let key = grant_key(tool);
            if session_has(&key) {
                return Ok(());
            }
            if !can_ask {
                return Err(format!("NOT called. {} needs a yes ({} is ask), and nobody can answer here. Report that the task needs it.", tool, where_set()));
            }
            let _one = ASKING.lock();
            if session_has(&key) {
                return Ok(());
            }
            match ask(&[question(tool, args)]) {
                crate::ask::Reply::Answers(a) => match a.first().and_then(|a| a.labels.first()).map(String::as_str) {
                    Some(ONCE) => Ok(()),
                    Some(SESSION_YES) => {
                        grant_session(&key);
                        Ok(())
                    }
                    Some(ALWAYS) => {
                        grant_session(&key);
                        let target = group_of(tool).map(|g| g.key.to_string()).unwrap_or_else(|| format!("tools.{}", tool));
                        // A failed write still lets this call run; the person said yes.
                        let _ = set(ctx, &target, Level::Allow);
                        Ok(())
                    }
                    _ => Err(format!("NOT called. The person said no to {}. Do not try it again in this turn.", tool)),
                },
                _ => Err(format!("NOT called. {} needs a yes and the dialog closed without one.", tool)),
            }
        }
    }
}

/// The raw `config.json` of this root, without the defaults merged in.
fn raw_config(ctx: &Ctx) -> Value {
    std::fs::read_to_string(ctx.root.join("config.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}))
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
    Ok(format!("{} is {} now.", target, level.word()))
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
               "effective": effective.word(), "session": session_has(g.key)})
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
        let session = if own == Level::Ask && session_has(g.key) { " (yes for this session)" } else { "" };
        out.push_str(&format!("{:<10} {:<6}{} {}\n", g.key, own.word(), session, g.what));
    }
    if let Some(tools) = ctx.cfg["permissions"]["tools"].as_object().filter(|t| !t.is_empty()) {
        out.push_str("\nSingle tools\n");
        for (tool, v) in tools {
            out.push_str(&format!("{:<14} {}\n", tool, v.as_str().unwrap_or("?")));
        }
    }
    if ctx.cfg["_scope_permissions"].is_object() || !env_layer().is_null() {
        out.push_str("\nA profile or the parent process narrows these for this run.\n");
    }
    out.push_str("\n/permissions GROUP allow|ask|deny · /permissions tools.NAME allow|ask|deny · /permissions reset forgets the yes of this session\n");
    out
}

/// `/permissions` and `penelope permissions`: no argument shows, `GROUP LEVEL` sets, `reset` forgets session grants.
pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    match args {
        [] => Ok(report(ctx)),
        [one] if one == "list" || one == "show" => Ok(report(ctx)),
        [one] if one == "reset" => {
            reset_session();
            Ok("The yes answers of this session are forgotten. The settings are unchanged.".to_string())
        }
        [one] if one == "json" => Ok(serde_json::to_string_pretty(&rows_json(ctx)).unwrap_or_default()),
        [target, word] => {
            let l = Level::parse(word).ok_or_else(|| format!("{} is no level. Use allow, ask or deny.", word))?;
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

/// The value a child process gets as `PENELOPE_PERMISSIONS`: the strictest level per group and per named tool.
pub fn env_value(ctx: &Ctx) -> Option<String> {
    let mut out = json!({});
    let mut any = false;
    for g in GROUPS {
        let l = g.tools.iter().map(|t| level(ctx, t)).min().unwrap_or(Level::Allow);
        if l != Level::Allow {
            out[g.key] = json!(l.word());
            any = true;
        }
    }
    let mut tools = json!({});
    for layer in [&ctx.cfg["permissions"], &ctx.cfg["_scope_permissions"]] {
        if let Some(map) = layer["tools"].as_object() {
            for name in map.keys() {
                let l = level(ctx, name);
                if l != Level::Allow {
                    tools[name.as_str()] = json!(l.word());
                    any = true;
                }
            }
        }
    }
    if tools.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
        out["tools"] = tools;
    }
    any.then(|| out.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ask::{Answer, Reply};

    fn ctx(name: &str, perms: Value) -> Ctx {
        let dir = std::env::temp_dir().join(format!("penelope-perms-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), json!({"permissions": perms}).to_string()).unwrap();
        crate::config::load(&dir)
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
        reset_session();
        assert!(gate_with(&c, "memory_note", &json!({}), false, &answer(ONCE)).unwrap_err().contains("nobody can answer"));
        assert!(gate_with(&c, "memory_note", &json!({}), true, &answer(NO)).unwrap_err().contains("said no"));
        assert!(gate_with(&c, "memory_note", &json!({}), true, &|_| Reply::Closed).is_err());
        assert!(gate_with(&c, "memory_note", &json!({}), true, &answer(ONCE)).is_ok());
        assert!(gate_with(&c, "memory_note", &json!({}), false, &answer(NO)).is_err(), "once is not kept");
    }

    #[test]
    fn a_session_yes_is_kept_and_always_writes_the_settings() {
        let c = ctx("always", json!({"computer": "ask"}));
        reset_session();
        assert!(gate_with(&c, "screen", &json!({}), true, &answer(ALWAYS)).is_ok());
        assert!(gate_with(&c, "cursor", &json!({}), false, &answer(NO)).is_ok(), "the yes covers the group");
        let again = crate::config::load(&c.root);
        assert_eq!(again.cfg["permissions"]["computer"], json!("allow"));
        reset_session();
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
}
