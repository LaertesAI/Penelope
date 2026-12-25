//! The small JSON API between the core and a frontend.
//!
//! Every function here is a plain call with Serde data. The command line uses the modules directly; a desktop layer
//! uses these snapshots and commands so that it never reaches into a private field or copies a rule.

use crate::config::{self, Ctx};
use crate::{auth, autoroute, backend, clusters, cost, providers};
use serde_json::{json, Value};
use std::path::Path;

/// The folder Penelope would use here, loaded.
pub fn root() -> Ctx {
    config::load(&config::find_root(None))
}

/// One folder, loaded.
pub fn load(root: &Path) -> Ctx {
    config::load(root)
}

/// One turn of a chat. The callback receives the events while the turn runs.
pub fn chat(
    ctx: &Ctx,
    chat: &mut backend::Chat,
    text: &str,
    memory: &str,
    on: &mut dyn FnMut(backend::Event),
) -> Result<String, String> {
    let expanded = crate::plugins::expand_slash(ctx, text);
    chat.turn_with(ctx, expanded.as_deref().unwrap_or(text), memory, on)
}

/// One event as JSON. The desktop sends this over its event channel.
pub fn event_json(event: &backend::Event) -> Value {
    serde_json::to_value(event).unwrap_or_else(|_| json!({"type": "unknown"}))
}

/// The provider table with the state of each key and the roles that use it now.
pub fn provider_rows(ctx: &Ctx) -> Value {
    let mut out = Vec::new();
    for p in providers::TABLE {
        let roles: Vec<&str> = ["main", "weak", "scout"]
            .into_iter()
            .filter(|role| {
                providers::of(&ctx.cfg[*role])
                    .map(|x| x.name == p.name)
                    .unwrap_or(false)
            })
            .collect();
        out.push(json!({
            "name": p.name, "label": p.label, "kind": p.kind, "base": p.base, "key_env": p.key_env,
            "key_optional": p.key_optional, "model": p.model, "note": p.note,
            "state": providers::state_of(p), "connected": providers::connected(p),
            "stored_key": auth::has(p.name), "roles": roles,
        }));
    }
    Value::Array(out)
}

/// The chat models of one provider, with the effort levels it accepts and the mark `new`. The fetched list wins, the
/// catalog is the floor.
pub fn model_rows(ctx: &Ctx, provider: &str) -> Value {
    Value::Array(crate::models::picker_rows(ctx, provider))
}

/// Writes one provider setting for a role. The message of the core is returned unchanged.
pub fn set_provider(
    ctx: &mut Ctx,
    provider: &str,
    role: &str,
    model: Option<&str>,
    workspace: Option<&str>,
    base_url: Option<&str>,
) -> Result<String, String> {
    let mut args = vec![provider.to_string(), "--role".to_string(), role.to_string()];
    if let Some(m) = model.filter(|m| !m.trim().is_empty()) {
        args.push("--model".to_string());
        args.push(m.to_string());
    }
    if let Some(w) = workspace.filter(|w| !w.trim().is_empty()) {
        args.push("--workspace".to_string());
        args.push(w.to_string());
    }
    if let Some(b) = base_url.filter(|b| !b.trim().is_empty()) {
        args.push("--base-url".to_string());
        args.push(b.to_string());
    }
    let said = providers::use_provider(ctx, &args);
    if said.starts_with("NOT ") {
        Err(said)
    } else {
        Ok(said)
    }
}

/// Stores one API key. It goes to the Secret Service, or to the 0600 file. The key is never returned.
pub fn save_key(provider: &str, key: &str) -> Result<String, String> {
    let where_ = auth::store(provider, key)?;
    crate::workers::wake(provider);
    Ok(format!(
        "{}: key stored in {}. It is never shown again.",
        provider, where_
    ))
}

/// Removes one stored key.
pub fn remove_key(provider: &str) -> String {
    auth::remove(provider)
}

/// The stored-key state of every provider. No key and no length is ever returned.
pub fn key_rows(_ctx: &Ctx) -> Value {
    Value::Array(providers::TABLE.iter().map(|p| json!({
        "name": p.name, "label": p.label, "key_env": p.key_env, "state": providers::state_of(p),
        "stored": auth::has(p.name), "connected": providers::connected(p),
    })).collect())
}

/// Field names in a role that hold a key. `settings_json` returns only whether one is set.
const SECRET_FIELDS: [&str; 4] = ["api_key", "key", "token", "secret"];

/// One role entry without its secrets. A key field becomes `"<field>_set": true`; every header value becomes
/// `"(hidden)"`, because `llm.rs` sends the headers as they are and one may carry `Authorization`.
fn redact_role(model: &Value) -> Value {
    let mut out = model.clone();
    if let Some(obj) = out.as_object_mut() {
        for field in SECRET_FIELDS {
            if obj.remove(field).is_some() {
                obj.insert(format!("{}_set", field), json!(true));
            }
        }
        if let Some(headers) = obj.get_mut("headers").and_then(Value::as_object_mut) {
            for value in headers.values_mut() {
                *value = json!("(hidden)");
            }
        }
    }
    out
}

/// The settings the desktop may show and change. No key and no header value is returned.
pub fn settings_json(ctx: &Ctx) -> Value {
    let roles = match ctx.cfg["roles"].as_object() {
        Some(map) => Value::Object(
            map.iter()
                .map(|(name, model)| (name.clone(), redact_role(model)))
                .collect(),
        ),
        None => ctx.cfg["roles"].clone(),
    };
    json!({
        "root": ctx.root.display().to_string(),
        "main": redact_role(&ctx.cfg["main"]), "weak": redact_role(&ctx.cfg["weak"]),
        "scout": redact_role(&ctx.cfg["scout"]),
        "roles": roles, "route": ctx.cfg["route"].as_str().unwrap_or("fixed"),
        "sandbox": ctx.cfg["sandbox"].as_str().unwrap_or("off"),
        "run_policy": ctx.cfg["run_policy"].as_str().unwrap_or("safe"),
        "edit_policy": ctx.cfg["edit_policy"].as_str().unwrap_or("ask"),
        "access": crate::access::rows(&ctx.cfg),
        "approvals": if crate::config::approvals_none(&ctx.cfg) { "none" } else { "ask" },
        "eurykleia": ctx.cfg["eurykleia"].as_str().unwrap_or("on"),
        "delegate": ctx.cfg["delegate"].as_str().unwrap_or("auto"),
        "mode": ctx.cfg["mode"].as_str().unwrap_or("auto"),
        "prices": ctx.cfg["prices"],
        "monthly_budget_eur": ctx.cfg["monthly_budget_eur"],
        "session_budget_eur": ctx.cfg["session_budget_eur"],
        "eur_per_usd": ctx.cfg["eur_per_usd"],
        "test_command": ctx.cfg["test_command"],
        "doctor": crate::doctor::text(ctx),
    })
}

/// One euro field of the settings as a number. A number or a numeric string (the value of an HTML input) is
/// accepted; an empty string or null clears the field. A negative value, or zero for `eur_per_usd`, is an error.
fn number_field(key: &str, value: &Value) -> Result<Value, String> {
    let n = match value {
        Value::Null => return Ok(Value::Null),
        Value::Number(n) => n.as_f64(),
        Value::String(s) if s.trim().is_empty() => return Ok(Value::Null),
        Value::String(s) => s.trim().replace(',', ".").parse::<f64>().ok(),
        _ => None,
    };
    let n = n
        .filter(|n| n.is_finite())
        .ok_or_else(|| format!("{} must be a number", key))?;
    if n < 0.0 || (key == "eur_per_usd" && n == 0.0) {
        return Err(format!(
            "{} must be {}",
            key,
            if key == "eur_per_usd" {
                "above 0"
            } else {
                "0 or more"
            }
        ));
    }
    Ok(json!(n))
}

/// Writes the settings a desktop may change. Keys, paths and other fields stay out of this list.
///
/// A changed `mode` sets the same policies as `penelope mode NAME`, through `mode::preset`; the policy fields it
/// sets are then not taken from the patch, so a panel that sends every field cannot keep `power` policies under
/// `safe`. Nothing is written when one field is wrong.
pub fn save_settings(ctx: &mut Ctx, patch: &Value) -> Result<(), String> {
    save_settings_in(ctx, patch, &crate::platform::penelope_home())?;
    crate::config::apply_approvals(&mut ctx.cfg);
    Ok(())
}

/// `save_settings` with the home folder given. `approvals` is written to the config of that folder only, never to
/// the project config: a project cannot switch the questions off.
fn save_settings_in(ctx: &mut Ctx, patch: &Value, home: &std::path::Path) -> Result<(), String> {
    let allowed = [
        "sandbox",
        "run_policy",
        "edit_policy",
        "eurykleia",
        "delegate",
        "route",
        "test_command",
    ];
    let was_none = crate::config::approvals_none(&ctx.cfg);
    let new_approvals = match patch.get("approvals") {
        None => None,
        Some(Value::Null) => Some(false),
        Some(Value::String(s)) => Some(s.trim() == "none"),
        Some(_) => return Err("approvals must be a string".to_string()),
    };
    let numbers = ["monthly_budget_eur", "session_budget_eur", "eur_per_usd"];
    let mut cfg = ctx.cfg.clone();
    let new_mode = match patch.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => {
            let name = name.trim().to_lowercase();
            if name != crate::mode::current(ctx) || !crate::mode::names().contains(&name.as_str()) {
                Some(crate::mode::preset(&mut cfg, &name)?)
            } else {
                None
            }
        }
        Some(_) => return Err("mode must be a string".to_string()),
    };
    // An access level sets both policies; the policy fields of the same patch are then not taken.
    let new_access = match patch.get("access") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(crate::access::preset(&mut cfg, name)?),
        Some(_) => return Err("access must be a string".to_string()),
    };
    for key in allowed {
        if (new_mode.is_some() && ["run_policy", "edit_policy", "delegate"].contains(&key))
            || (new_access.is_some() && ["run_policy", "edit_policy"].contains(&key)) {
            continue;
        }
        if let Some(value) = patch.get(key) {
            if value.is_string() || value.is_null() {
                cfg[key] = value.clone();
            } else {
                return Err(format!("{} must be a string", key));
            }
        }
    }
    for key in numbers {
        if let Some(value) = patch.get(key) {
            cfg[key] = number_field(key, value)?;
        }
    }
    if let Some(prices) = patch.get("prices").and_then(Value::as_object) {
        if !cfg["prices"].is_object() {
            cfg["prices"] = json!({});
        }
        for (name, price) in prices {
            let ok = price
                .as_array()
                .map(|a| {
                    a.len() == 2
                        && a.iter()
                            .all(|x| x.as_f64().map(|n| n >= 0.0).unwrap_or(false))
                })
                .unwrap_or(false);
            if !ok {
                return Err(format!(
                    "price for {} must be [input, output] in dollars per million tokens",
                    name
                ));
            }
            cfg["prices"][name.as_str()] = price.clone();
        }
    }
    // Only the keys this screen may change are written, under the lock; every other key on disk stays as it is.
    let copy = Ctx { root: ctx.root.clone(), cfg: cfg.clone() };
    let mut keys = vec!["sandbox", "run_policy", "edit_policy", "eurykleia", "delegate", "route", "test_command",
                        "monthly_budget_eur", "session_budget_eur", "eur_per_usd", "prices", "mode", "auto_learn",
                        "privacy", "agent_verify"];
    // Under approvals "none" the policies are "all" in memory only. They are written when the patch sets them itself.
    if crate::config::approvals_none(&ctx.cfg) {
        let own = |k: &str| patch.get(k).map(|v| !v.is_null()).unwrap_or(false);
        if !own("run_policy") && !own("access") && !own("mode") { keys.retain(|k| *k != "run_policy"); }
        if !own("edit_policy") && !own("access") && !own("mode") { keys.retain(|k| *k != "edit_policy"); }
    }
    crate::config::save_keys(&copy, &keys)?;
    if let Some(none) = new_approvals {
        crate::config::set_approvals_at(home, none)?;
        if none { cfg["approvals"] = json!("none"); } else if let Some(o) = cfg.as_object_mut() { o.remove("approvals"); }
    }
    ctx.cfg = cfg;
    crate::config::force_policies(&mut ctx.cfg);
    // Out of none: the policies in memory were "all"; they come back from the file.
    if was_none && !crate::config::approvals_none(&ctx.cfg) {
        crate::config::restore_policies(&mut ctx.cfg, &ctx.root);
    }
    Ok(())
}

/// The rows of `usage.json`, with the euro of each row at the prices in the settings.
pub fn usage_rows(ctx: &Ctx) -> Value {
    let v: Value = std::fs::read_to_string(ctx.root.join("usage.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({"models": {}}));
    let mut rows = Vec::new();
    if let Some(models) = v["models"].as_object() {
        for e in models.values() {
            let model = e["model"].as_str().unwrap_or("");
            let (tin, tout) = (
                e["in"].as_u64().unwrap_or(0),
                e["out"].as_u64().unwrap_or(0),
            );
            rows.push(json!({
                "role": e["role"].as_str().unwrap_or(""), "model": model,
                "calls": e["calls"].as_u64().unwrap_or(0), "in": tin, "out": tout,
                "eur": cost::euro_for(ctx, model, tin, tout),
            }));
        }
    }
    rows.sort_by(|a, b| {
        b["eur"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["eur"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Value::Array(rows)
}

/// Cost, escalation and budget in one snapshot for the eval screen.
pub fn costs_json(ctx: &Ctx) -> Value {
    let (tasks, escalated) = autoroute::counters(ctx);
    let v: Value = std::fs::read_to_string(ctx.root.join("usage.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({"models": {}}));
    let saved = cost::saved_summary(ctx);
    json!({
        "total_eur": cost::total_eur(ctx),
        "month_eur": cost::month_eur(ctx),
        "today_eur": cost::today_eur(ctx),
        "today_saved_eur": saved["today_saved_eur"],
        "month_saved_eur": saved["month_saved_eur"],
        "total_saved_eur": saved["total_saved_eur"],
        "today_cache_saved_eur": saved["today_cache_saved_eur"],
        "today_routing_saved_eur": saved["today_routing_saved_eur"],
        "month_cache_saved_eur": saved["month_cache_saved_eur"],
        "month_routing_saved_eur": saved["month_routing_saved_eur"],
        "total_cache_saved_eur": saved["total_cache_saved_eur"],
        "total_routing_saved_eur": saved["total_routing_saved_eur"],
        "budget": cost::budget_summary(ctx),
        "monthly_budget_eur": ctx.cfg["monthly_budget_eur"],
        "eur_per_usd": ctx.cfg["eur_per_usd"],
        "rows": usage_rows(ctx),
        "route": {"tasks": tasks, "escalated": escalated, "rate": if tasks > 0 { escalated as f64 * 100.0 / tasks as f64 } else { 0.0 },
                   "reasons": v["route"]["reasons"]},
        "privacy": v["privacy"],
        "subscription": crate::auth::claude_status(),
        "summary": cost::summary(ctx),
    })
}

/// Every cluster as a tree node with its parts and its cost. The cost comes from the `cluster:NAME` rows of usage.json.
pub fn clusters_json(ctx: &Ctx) -> Value {
    let list = clusters::list(ctx);
    let usage: Value = std::fs::read_to_string(ctx.root.join("usage.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({"models": {}}));
    let cluster_rows: Vec<&Value> = usage["models"]
        .as_object()
        .map(|m| m.values().collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    for c in list {
        let role = format!("cluster:{}", c.name);
        let mut eur = 0.0;
        let mut calls = 0u64;
        for e in &cluster_rows {
            if e["role"].as_str() != Some(role.as_str()) {
                continue;
            }
            let model = e["model"].as_str().unwrap_or("");
            let (tin, tout) = (
                e["in"].as_u64().unwrap_or(0),
                e["out"].as_u64().unwrap_or(0),
            );
            eur += cost::euro_for(ctx, model, tin, tout).unwrap_or(0.0);
            calls += e["calls"].as_u64().unwrap_or(0);
        }
        out.push(json!({
            "id": c.id, "name": c.name, "profile": c.profile, "parent": c.parent, "depth": c.depth,
            "state": c.state, "done": c.done, "total": c.total, "started": c.started, "updated": c.updated,
            "task": c.task, "error": c.error, "worktree": c.worktree, "branch": c.branch,
            "shadow": c.shadow, "shadow_of": c.shadow_of, "match_rate": c.match_rate,
            "quorum_agreed": c.quorum_agreed, "quorum_escalated": c.quorum_escalated,
            "escalated": c.escalated, "escalated_parts": c.escalated_parts, "escalated_model": c.escalated_model,
            "parts": c.parts.iter().map(|p| json!({"name": p.name, "slot": p.slot, "role": p.role, "model": p.model,
                                                    "state": p.state, "error": p.error})).collect::<Vec<_>>(),
            "eur": eur, "calls": calls,
        }));
    }
    Value::Array(out)
}

/// The eval runs under `.penelope/eval/runs`, newest first, one row per setup.
pub fn eval_runs(ctx: &Ctx) -> Value {
    let dir = ctx.root.join("eval").join("runs");
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
                .collect()
        })
        .unwrap_or_default();
    files.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    files.reverse();
    let mut out = Vec::new();
    for path in files.into_iter().take(30) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let results = v["results"].as_array().cloned().unwrap_or_default();
        for r in results {
            let tasks = r["tasks"].as_array().cloned().unwrap_or_default();
            let passed = tasks
                .iter()
                .filter(|t| t["passed"].as_bool().unwrap_or(false))
                .count();
            out.push(json!({
                "id": r["run_id"].as_str().or_else(|| v["id"].as_str()).unwrap_or(""),
                "setup": r["setup"].as_str().unwrap_or(""), "model": r["model"].as_str().unwrap_or(""),
                "started": v["started"].as_str().unwrap_or(""), "tasks": tasks.len(), "passed": passed,
                "eur": tasks.iter().filter_map(|t| t["eur"].as_f64()).sum::<f64>(),
                "wall_ms": tasks.iter().filter_map(|t| t["wall_ms"].as_u64()).sum::<u64>(),
            }));
        }
    }
    Value::Array(out)
}

/// The last eval run as one object, or null.
pub fn last_eval(ctx: &Ctx) -> Value {
    eval_runs(ctx)
        .as_array()
        .and_then(|a| a.first().cloned())
        .unwrap_or(Value::Null)
}

/// One cluster by id, with its report text. `None` when the id is unknown.
pub fn cluster_detail(ctx: &Ctx, id: &str) -> Option<Value> {
    let list = clusters_json(ctx);
    let found = list
        .as_array()?
        .iter()
        .find(|c| c["id"].as_str() == Some(id))?
        .clone();
    let status = clusters::status_text(ctx, Some(id));
    Some(json!({"cluster": found, "status": status,
                "report": std::fs::read_to_string(ctx.root.join("clusters").join(id).join("report.txt")).unwrap_or_default()}))
}

/// The attachment store as cards: name, size, type, origin, level and a preview of the summary.
pub fn attachments_json(ctx: &Ctx) -> Value {
    let mut out = Vec::new();
    for a in crate::attach::list(ctx) {
        let origin = crate::attach::origin(&a);
        let uri = a.uri();
        out.push(json!({
            "sha256": a.sha256, "name": a.name, "bytes": a.bytes, "mime": a.mime, "lines": a.lines,
            "level": a.level, "origin": origin, "summary": a.summary, "uri": uri, "links": a.links,
        }));
    }
    out.sort_by(|a: &Value, b: &Value| {
        b["bytes"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["bytes"].as_u64().unwrap_or(0))
    });
    Value::Array(out)
}

/// The settings of the side panel with every default filled in:
/// `{"open", "side", "width", "sections": {id: bool}, "collapsed": [id], "order": [id], "ids": [id], "min_width", "max_width"}`.
pub fn panel_json(ctx: &Ctx) -> Value {
    crate::panel::read(&ctx.cfg).to_json()
}

/// Changes the panel settings and writes them to `config.json`. The patch holds any of `open`, `side`, `width`,
/// `sections` (merged), `collapsed` and `order`. Nothing is written when one field is wrong.
pub fn panel_save(ctx: &mut Ctx, patch: &Value) -> Result<(), String> {
    let mut cfg = ctx.cfg.clone();
    crate::panel::apply_patch(&mut cfg, patch)?;
    // Only the panel key is written, under the lock; a newer permission or provider change on disk stays.
    let copy = Ctx { root: ctx.root.clone(), cfg: cfg.clone() };
    crate::config::save_paths(&copy, &[&["panel"]])?;
    ctx.cfg = cfg;
    Ok(())
}

/// The ui block of the active mod with its stylesheet and the component registry; see `mods::ui_json`.
pub fn mod_ui_json(ctx: &Ctx) -> Value {
    crate::mods::ui_json(ctx)
}

/// The cost mode and the last logged escalation.
pub fn route_state(ctx: &Ctx) -> Value {
    let v: Value = std::fs::read_to_string(ctx.root.join("usage.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({"models": {}}));
    let (tasks, escalated) = autoroute::counters(ctx);
    let last = v["route"]["log"]
        .as_array()
        .and_then(|l| l.last())
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "mode": if autoroute::is_auto(ctx) { "auto" } else { "fixed" },
        "active": autoroute::active(ctx),
        "tasks": tasks, "escalated": escalated,
        "rate": if tasks > 0 { escalated as f64 * 100.0 / tasks as f64 } else { 0.0 },
        "reasons": v["route"]["reasons"], "last": last,
        "label": route_label(ctx, None),
    })
}

/// The line under the composer: fixed, or auto with the model and the escalation.
pub fn route_label(ctx: &Ctx, chat: Option<&backend::Chat>) -> String {
    if ctx.cfg["route"].as_str().map(|s| s.trim().eq_ignore_ascii_case("triangle")).unwrap_or(false) {
        let m = ctx.cfg["main"]["model"].as_str().unwrap_or("orchestrator");
        return format!("triangle · {}", m);
    }
    autoroute::label(ctx, chat.map(|c| c.route_id())).unwrap_or_else(|| {
        format!(
            "fixed · {} {}",
            ctx.cfg["main"]["model"].as_str().unwrap_or("?"),
            ctx.cfg["main"]["effort"].as_str().unwrap_or("")
        )
    })
}

/// How long a finished cluster stays on the run cards, in seconds.
const RECENT_SECS: u64 = 600;
/// A cluster that has not written for this long and is not final counts as dead: its process is gone.
const STALE_SECS: u64 = 1800;

/// The run cards for a front end to poll every few seconds:
/// `{"runs": [{id, kind, title, phase, done, total, eur, state, started}]}`. `kind` is `cluster`, `workflow` or
/// `factory`; `state` is `running`, `done`, `failed` or `stopped`; `started` is seconds since 1970. Clusters come
/// from the cluster files (a part that works is the `phase`; `done` and `total` count the parts; a cluster is shown
/// while it runs and for 10 minutes after it ended), workflow runs from their journals (the last phase, agents
/// done), factories from the marker of a run in progress. Spawned parts and the cluster of a running factory are not
/// cards of their own. Running cards come first, then the newest.
pub fn run_cards(ctx: &Ctx) -> Value {
    let now = cost::now();
    let mut runs: Vec<Value> = Vec::new();
    let factories = crate::factories::running(ctx);
    let eur_of: std::collections::HashMap<String, f64> = clusters_json(ctx).as_array().map(|a| a.iter()
        .filter_map(|c| Some((c["id"].as_str()?.to_string(), c["eur"].as_f64().unwrap_or(0.0)))).collect()).unwrap_or_default();
    for c in clusters::list(ctx) {
        if c.parent.is_some() || factories.iter().any(|(name, _, _)| *name == c.profile) {
            continue;
        }
        let live = matches!(c.state.as_str(), "queued" | "working" | "validating" | "killing");
        let state = match c.state.as_str() {
            _ if live && now.saturating_sub(c.updated) > STALE_SECS => continue,
            "queued" | "working" | "validating" | "killing" => "running",
            "done" => "done",
            "killed" => "stopped",
            _ => "failed",
        };
        if !live && now.saturating_sub(c.updated) > RECENT_SECS {
            continue;
        }
        let working = c.parts.iter().find(|p| p.state == "working").map(|p| p.name.clone());
        let title: String = c.task.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(100).collect();
        runs.push(json!({"id": c.id, "kind": "cluster", "title": if title.is_empty() { c.name.clone() } else { title },
                         "phase": working.unwrap_or_else(|| c.state.clone()), "done": c.done, "total": c.total,
                         "eur": eur_of.get(&c.id).copied().unwrap_or(0.0), "state": state, "started": c.started}));
    }
    for w in crate::workflows::live_runs(ctx) {
        runs.push(json!({"id": w["id"], "kind": "workflow", "title": w["name"], "phase": w["phase"], "done": w["done"], "total": w["total"],
                         "eur": w["eur"], "state": w["state"], "started": w["started"]}));
    }
    for (name, started, goal) in factories {
        let title: String = goal.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(100).collect();
        runs.push(json!({"id": name, "kind": "factory", "title": if title.is_empty() { name.clone() } else { title }, "phase": "running",
                         "done": 0, "total": 1, "eur": 0.0, "state": "running", "started": started}));
    }
    runs.sort_by(|a, b| (b["state"] == "running").cmp(&(a["state"] == "running")).then(b["started"].as_u64().cmp(&a["started"].as_u64())));
    json!({"runs": runs})
}

/// `penelope runs`: the run cards as text, one line each, running first.
pub fn runs_text(ctx: &Ctx) -> String {
    let cards = run_cards(ctx);
    let rows = cards["runs"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        return "no run is going and none ended in the last 10 minutes\n".to_string();
    }
    let mut out = format!("{:<9} {:<8} {:>5}  {:>8}  {:<28} {}\n", "state", "kind", "parts", "EUR", "phase", "title");
    for r in rows {
        out.push_str(&format!("{:<9} {:<8} {:>5}  {:>8.4}  {:<28} {}\n", r["state"].as_str().unwrap_or(""), r["kind"].as_str().unwrap_or(""),
                              format!("{}/{}", r["done"], r["total"]), r["eur"].as_f64().unwrap_or(0.0),
                              r["phase"].as_str().unwrap_or("").chars().take(28).collect::<String>(), r["title"].as_str().unwrap_or("")));
    }
    out
}

/// The command of ScreenCodec: `screencodec.command`, else `screencodec-mcp` on the PATH. None when no file is there.
fn screen_command(ctx: &Ctx) -> Option<std::path::PathBuf> {
    let configured = ctx.cfg["screencodec"]["command"].as_str().unwrap_or("").trim();
    if configured.is_empty() {
        config::which("screencodec-mcp")
    } else {
        Some(std::path::PathBuf::from(configured)).filter(|p| p.is_file() || config::which(configured).is_some())
    }
}

/// What a settings screen needs to show ScreenCodec:
/// `{"installed", "command": path|null, "desktop": "off"|"ask"|"on", "desktop_input": "off"|"on", "wayland",
/// "input_tool": "ydotool"|"xdotool"|null, "hint"}`. `desktop` is the capture of the real screen: `off`, `ask`
/// (each capture needs a local yes) or `on`. `desktop_input` lets ScreenCodec click and type on the desktop. `hint`
/// says in one text what is missing, empty when nothing is.
pub fn screen_state(ctx: &Ctx) -> Value {
    let command = screen_command(ctx);
    let desktop = crate::screenstate::desktop(ctx).word();
    let desktop_input = crate::screenstate::desktop_input(ctx).word();
    let wayland = std::env::var("WAYLAND_DISPLAY").map(|v| !v.trim().is_empty()).unwrap_or(false);
    // Wayland takes ydotool; X11 takes xdotool (the order `cursor` uses).
    let input_tool = if cfg!(target_os = "linux") {
        let (x, y) = (config::which("xdotool").is_some(), config::which("ydotool").is_some());
        if wayland && y { Some("ydotool") } else if x { Some("xdotool") } else if y { Some("ydotool") } else { None }
    } else {
        None
    };
    let mut hint = Vec::new();
    if command.is_none() {
        hint.push("ScreenCodec is not installed: put screencodec-mcp on the PATH or set screencodec.command.".to_string());
    }
    if cfg!(target_os = "linux") && input_tool.is_none() && (desktop_input == "on" || desktop != "off") {
        let helper = crate::platform::input_binary().is_file();
        hint.push(if wayland && !helper {
            "Clicks and typing on the desktop need ydotool (with ydotoold) or the uinput helper: run penelope input install.".to_string()
        } else if !wayland {
            "Clicks and typing on the desktop need xdotool or ydotool: install one of them.".to_string()
        } else {
            "No ydotool: the uinput helper is installed; penelope input enable points ScreenCodec at it.".to_string()
        });
    }
    hint.extend(crate::screenstate::problems(ctx));
    json!({"installed": command.is_some(), "command": command.map(|p| p.display().to_string()), "desktop": desktop,
           "hosts": crate::webhosts::entries(ctx), "desktop_input": desktop_input, "wayland": wayland, "input_tool": input_tool, "hint": hint.join(" "),
           "state": crate::screenstate::line(ctx).trim_start_matches("6. ")})
}

/// Writes `screencodec.desktop` (`off`, `ask` or `on`) and `screencodec.desktop_input` (`off`, `on` or a boolean) from
/// the patch, and nothing else. A value outside these is an error and nothing is written. A running ScreenCodec
/// process restarts at its next call, because the settings are part of its signature.
pub fn screen_save(ctx: &mut Ctx, patch: &Value) -> Result<(), String> {
    let mut cfg = ctx.cfg.clone();
    let mut paths: Vec<&[&str]> = Vec::new();
    if let Some(v) = patch.get("desktop").filter(|v| !v.is_null()) {
        match v.as_str() {
            Some(x @ ("off" | "ask" | "on")) => cfg["screencodec"]["desktop"] = json!(x),
            _ => match v.as_bool() {
                Some(b) => cfg["screencodec"]["desktop"] = json!(if b { "on" } else { "off" }),
                None => return Err("desktop must be off, ask or on".to_string()),
            },
        }
        paths.push(&["screencodec", "desktop"]);
    }
    if let Some(v) = patch.get("desktop_input").filter(|v| !v.is_null()) {
        let mode = match (v.as_str(), v.as_bool()) {
            (Some(x @ ("off" | "ask" | "on")), _) => x,
            (_, Some(true)) => "on",
            (_, Some(false)) => "off",
            _ => return Err("desktop_input must be off, ask or on".to_string()),
        };
        cfg["screencodec"]["desktop_input"] = json!(mode);
        paths.push(&["screencodec", "desktop_input"]);
    }
    // The websites Penelope opens in her own browser without asking.
    for key in ["host_add", "host_remove"] {
        if let Some(host) = patch.get(key).filter(|v| !v.is_null()) {
            let host = host.as_str().unwrap_or("");
            let list = if key == "host_add" { crate::webhosts::add(ctx, host)? } else { crate::webhosts::remove(ctx, host)? };
            cfg["screencodec"]["hosts"] = json!(list);
            ctx.cfg["screencodec"]["hosts"] = json!(list);
        }
    }
    if paths.is_empty() {
        return Ok(());
    }
    let copy = Ctx { root: ctx.root.clone(), cfg: cfg.clone() };
    config::save_paths(&copy, &paths)?;
    ctx.cfg = cfg;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn approvals_dirs(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base = std::env::temp_dir().join(format!("penelope-api-appr-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("home")).unwrap();
        std::fs::create_dir_all(base.join("proj")).unwrap();
        (base.join("proj"), base.join("home"))
    }

    #[test]
    fn a_website_is_added_and_removed_in_the_screen_settings() {
        let (proj, _) = approvals_dirs("hosts");
        let root = proj.join(".penelope");
        let mut ctx = crate::config::load(&root);
        screen_save(&mut ctx, &json!({"host_add": "https://Shop.example/cart"})).unwrap();
        screen_save(&mut ctx, &json!({"host_add": "*.example.org"})).unwrap();
        assert_eq!(screen_state(&ctx)["hosts"], json!(["shop.example", "*.example.org"]));
        screen_save(&mut ctx, &json!({"host_remove": "shop.example"})).unwrap();
        assert_eq!(screen_state(&ctx)["hosts"], json!(["*.example.org"]));
        assert_eq!(screen_state(&crate::config::load(&root))["hosts"], json!(["*.example.org"]), "the file holds it");
        assert!(screen_save(&mut ctx, &json!({"host_add": "no host"})).is_err());
    }

    #[test]
    fn the_settings_show_the_approvals_value() {
        let mut ctx = Ctx { root: std::env::temp_dir(), cfg: crate::config::default_config() };
        assert_eq!(settings_json(&ctx)["approvals"], "ask");
        ctx.cfg["approvals"] = json!("none");
        assert_eq!(settings_json(&ctx)["approvals"], "none");
    }

    #[test]
    fn leaving_approvals_none_brings_the_policies_back_from_the_file() {
        let (proj, home) = approvals_dirs("leave");
        std::fs::write(proj.join("config.json"), r#"{"run_policy": "ask", "edit_policy": "never"}"#).unwrap();
        let mut ctx = Ctx { root: proj.clone(), cfg: crate::config::default_config() };
        ctx.cfg["run_policy"] = json!("ask");
        ctx.cfg["edit_policy"] = json!("never");
        save_settings_in(&mut ctx, &json!({"approvals": "none"}), &home).unwrap();
        assert_eq!((ctx.cfg["run_policy"].as_str(), ctx.cfg["edit_policy"].as_str()), (Some("all"), Some("all")));
        let home_cfg = std::fs::read_to_string(home.join("config.json")).unwrap();
        assert!(home_cfg.contains("\"approvals\": \"none\""), "{}", home_cfg);
        let proj_cfg = std::fs::read_to_string(proj.join("config.json")).unwrap();
        assert!(!proj_cfg.contains("approvals") && !proj_cfg.contains("\"all\""), "the project file gets neither: {}", proj_cfg);
        save_settings_in(&mut ctx, &json!({"sandbox": "bwrap"}), &home).unwrap();
        let proj_cfg = std::fs::read_to_string(proj.join("config.json")).unwrap();
        assert!(!proj_cfg.contains("\"all\""), "no policy all on disk under none: {}", proj_cfg);
        save_settings_in(&mut ctx, &json!({"approvals": "ask"}), &home).unwrap();
        assert_eq!((ctx.cfg["run_policy"].as_str(), ctx.cfg["edit_policy"].as_str()), (Some("ask"), Some("never")), "{}", ctx.cfg);
        assert!(!std::fs::read_to_string(home.join("config.json")).unwrap().contains("approvals"));
        let _ = std::fs::remove_dir_all(proj.parent().unwrap());
    }

    #[test]
    fn the_settings_patch_refuses_a_bad_price_and_keeps_keys_out() {
        let dir =
            std::env::temp_dir().join(format!("penelope-api-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ctx = load(&dir);
        assert!(save_settings(
            &mut ctx,
            &json!({"sandbox": "bwrap", "api_key": "sk-secret"})
        )
        .is_ok());
        assert_eq!(ctx.cfg["sandbox"], "bwrap");
        assert!(ctx.cfg["api_key"].is_null());
        assert!(save_settings(&mut ctx, &json!({"access": "full", "run_policy": "safe"})).is_ok());
        assert_eq!((ctx.cfg["run_policy"].as_str(), ctx.cfg["edit_policy"].as_str()), (Some("all"), Some("all")), "the level wins over a policy field");
        assert_eq!(settings_json(&ctx)["access"]["current"], "full");
        assert!(save_settings(&mut ctx, &json!({"access": "nope"})).unwrap_err().starts_with("NOT set."));
        assert_eq!(ctx.cfg["run_policy"], "all", "nothing changes on a wrong level");
        assert!(save_settings(&mut ctx, &json!({"prices": {"x": [1]}})).is_err());
        assert!(save_settings(&mut ctx, &json!({"prices": {"x": [1.0, 2.0]}})).is_ok());
        assert_eq!(ctx.cfg["prices"]["x"], json!([1.0, 2.0]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_provider_rows_never_carry_a_key() {
        let dir =
            std::env::temp_dir().join(format!("penelope-api-providers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = load(&dir);
        let rows = provider_rows(&ctx);
        let text = rows.to_string();
        assert!(text.contains("claude-cli") && text.contains("state"));
        assert!(!text.contains("sk-"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_ctx(tag: &str) -> (Ctx, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-api-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (load(&dir), dir)
    }

    #[test]
    fn the_run_cards_list_a_running_cluster_a_live_workflow_and_a_running_factory_and_no_dead_one() {
        let (ctx, dir) = temp_ctx("runs");
        assert_eq!(run_cards(&ctx), json!({"runs": []}));
        assert!(runs_text(&ctx).contains("no run is going"));
        let now = cost::now();
        let write = |id: &str, state: &str, updated: u64, parent: Option<&str>| {
            std::fs::create_dir_all(ctx.root.join("clusters")).unwrap();
            std::fs::write(ctx.root.join("clusters").join(format!("{}.json", id)), json!({
                "id": id, "name": id, "profile": "solo", "task": "build the thing\nand test it", "parent": parent, "state": state,
                "done": 1, "total": 3, "started": now - 60, "updated": updated,
                "parts": [{"name": "coder", "state": "done"}, {"name": "tests", "state": "working"}, {"name": "check", "state": "queued"}]}).to_string()).unwrap();
        };
        write("live-1", "working", now - 5, None);
        write("stale-1", "working", now - 4000, None);
        write("done-1", "done", now - 30, None);
        write("old-1", "done", now - 4000, None);
        write("bad-1", "blocked", now - 30, None);
        write("child-1", "working", now - 5, Some("live-1"));
        write("kill-1", "killed", now - 30, None);
        let runs = run_cards(&ctx)["runs"].as_array().unwrap().clone();
        let by = |id: &str| runs.iter().find(|r| r["id"] == id).cloned();
        let live = by("live-1").unwrap();
        assert_eq!((live["kind"].as_str(), live["state"].as_str(), live["phase"].as_str(), live["done"].as_u64(), live["total"].as_u64()),
                   (Some("cluster"), Some("running"), Some("tests"), Some(1), Some(3)));
        assert_eq!((live["title"].as_str(), live["started"].as_u64()), (Some("build the thing and test it"), Some(now - 60)));
        assert!(live["eur"].is_number());
        assert_eq!(by("done-1").unwrap()["state"], "done");
        assert_eq!(by("bad-1").unwrap()["state"], "failed");
        assert_eq!(by("kill-1").unwrap()["state"], "stopped");
        assert!(by("stale-1").is_none() && by("old-1").is_none() && by("child-1").is_none(), "{:?}", runs);
        assert_eq!(runs[0]["state"], "running", "running first");
        // a workflow run with a journal and a live process, one without a process, one that finished
        let wf = ctx.root.join("workflows");
        let id = "report-2026-11-29-164007-123";
        std::fs::create_dir_all(wf.join(id)).unwrap();
        std::fs::write(wf.join("report.rhai"), "agent(\"a\", #{}); agent(\"b\", #{}); agent(\"c\", #{});").unwrap();
        std::fs::write(wf.join(id).join("journal.jsonl"), "{\"phase\": \"collect\"}\n{\"key\": \"k1\", \"phase\": \"collect\", \"label\": \"a\", \"value\": 1, \"eur\": 0.02}\n{\"key\": \"k2\", \"phase\": \"write\", \"label\": \"b\", \"value\": 2, \"eur\": 0.03}\n").unwrap();
        std::fs::write(wf.join(id).join("run.json"), json!({"pid": std::process::id()}).to_string()).unwrap();
        std::fs::create_dir_all(wf.join("dead-2026-11-29-164007-124")).unwrap();
        std::fs::write(wf.join("dead-2026-11-29-164007-124").join("run.json"), r#"{"pid": 4000000000}"#).unwrap();
        std::fs::create_dir_all(wf.join("fin-2026-11-29-164007-125")).unwrap();
        std::fs::write(wf.join("fin-2026-11-29-164007-125").join("result.json"), "{}").unwrap();
        let runs = run_cards(&ctx)["runs"].as_array().unwrap().clone();
        let w = runs.iter().find(|r| r["id"] == id).unwrap();
        assert_eq!((w["kind"].as_str(), w["title"].as_str(), w["state"].as_str(), w["phase"].as_str(), w["done"].as_u64(), w["total"].as_u64()),
                   (Some("workflow"), Some("report"), Some("running"), Some("write"), Some(2), Some(3)), "{}", w);
        assert!((w["eur"].as_f64().unwrap() - 0.05).abs() < 1e-9);
        assert_eq!(runs.iter().find(|r| r["id"] == "fin-2026-11-29-164007-125").unwrap()["state"], "done");
        assert!(!runs.iter().any(|r| r["id"] == "dead-2026-11-29-164007-124"), "a journal of a dead process is no card");
        // a live process id with another start is a run that died: no running card
        if let Some(start) = crate::ask::pid_start(std::process::id()) {
            std::fs::create_dir_all(wf.join("reuse-2026-11-29-164007-126")).unwrap();
            std::fs::write(wf.join("reuse-2026-11-29-164007-126").join("journal.jsonl"), "{\"phase\": \"x\"}\n").unwrap();
            std::fs::write(wf.join("reuse-2026-11-29-164007-126").join("run.json"), json!({"pid": std::process::id(), "pid_start": start + 1}).to_string()).unwrap();
            let runs = run_cards(&ctx)["runs"].as_array().unwrap().clone();
            assert!(!runs.iter().any(|r| r["id"] == "reuse-2026-11-29-164007-126"), "a reused process id is no card");
            assert!(runs.iter().any(|r| r["id"] == id && r["state"] == "running"), "the live run stays");
        }
        // a running factory is a card, and its own cluster is not a second one
        crate::factories::new_factory(&ctx, "mail", "solo", Some("1h"), None, None, "check the mail", false, false).unwrap();
        write("mail-run", "working", now - 5, None);
        let text = std::fs::read_to_string(ctx.root.join("clusters").join("mail-run.json")).unwrap().replace("\"profile\":\"solo\"", "\"profile\":\"mail\"");
        std::fs::write(ctx.root.join("clusters").join("mail-run.json"), text).unwrap();
        std::fs::create_dir_all(ctx.root.join("factories").join("mail")).unwrap();
        std::fs::write(ctx.root.join("factories").join("mail").join("running.json"), json!({"pid": std::process::id(), "started": now - 20}).to_string()).unwrap();
        let runs = run_cards(&ctx)["runs"].as_array().unwrap().clone();
        let f = runs.iter().find(|r| r["kind"] == "factory").unwrap();
        assert_eq!((f["id"].as_str(), f["title"].as_str(), f["state"].as_str(), f["started"].as_u64()), (Some("mail"), Some("check the mail"), Some("running"), Some(now - 20)));
        assert!(!runs.iter().any(|r| r["id"] == "mail-run"), "{:?}", runs);
        let table = runs_text(&ctx);
        assert!(table.contains("running") && table.contains("workflow") && table.contains("factory") && table.contains("1/3"), "{}", table);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_screen_state_reports_the_command_the_modes_and_what_is_missing_and_the_save_writes_two_keys() {
        let (mut ctx, dir) = temp_ctx("screen");
        ctx.cfg["screencodec"]["command"] = json!(dir.join("no-such-screencodec").display().to_string());
        let s = screen_state(&ctx);
        assert_eq!((s["installed"].as_bool(), s["desktop"].as_str(), s["desktop_input"].as_str()), (Some(false), Some("ask"), Some("off")));
        assert!(s["command"].is_null() && s["wayland"].is_boolean() && s["hint"].as_str().unwrap().contains("not installed"), "{}", s);
        let fake = dir.join(if cfg!(windows) { "screencodec-mcp.exe" } else { "screencodec-mcp" });
        std::fs::write(&fake, "x").unwrap();
        ctx.cfg["screencodec"]["command"] = json!(fake.display().to_string());
        let s = screen_state(&ctx);
        assert_eq!((s["installed"].as_bool(), s["command"].as_str()), (Some(true), Some(fake.display().to_string().as_str())));
        assert!(!s["hint"].as_str().unwrap().contains("not installed"));
        assert!(matches!(s["input_tool"].as_str(), None | Some("ydotool") | Some("xdotool")));
        // the save writes only the two keys and refuses a value the settings do not know
        std::fs::write(ctx.root.join("config.json"), json!({"main": {"kind": "claude-cli", "model": "opus"}, "screencodec": {"hosts": "example.com"}}).to_string()).unwrap();
        screen_save(&mut ctx, &json!({"desktop": "ask", "desktop_input": true, "hosts": "evil.test", "command": "/bin/sh"})).unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(ctx.root.join("config.json")).unwrap()).unwrap();
        assert_eq!((saved["screencodec"]["desktop"].as_str(), saved["screencodec"]["desktop_input"].as_str()), (Some("ask"), Some("on")));
        assert_eq!((saved["screencodec"]["hosts"].as_str(), saved["main"]["model"].as_str()), (Some("example.com"), Some("opus")));
        assert!(saved["screencodec"]["command"].is_null(), "the command is not a key this screen writes: {}", saved);
        assert_eq!((screen_state(&ctx)["desktop"].as_str(), screen_state(&ctx)["desktop_input"].as_str()), (Some("ask"), Some("on")));
        assert!(screen_save(&mut ctx, &json!({"desktop": "view"})).unwrap_err().contains("off, ask or on"));
        assert!(screen_save(&mut ctx, &json!({"desktop_input": "maybe"})).unwrap_err().contains("off, ask or on"));
        screen_save(&mut ctx, &json!({"desktop": "off", "desktop_input": "ask"})).unwrap();
        assert_eq!((screen_state(&ctx)["desktop"].as_str(), screen_state(&ctx)["desktop_input"].as_str()), (Some("off"), Some("ask")));
        screen_save(&mut ctx, &json!({"desktop_input": "off"})).unwrap();
        assert_eq!(screen_state(&ctx)["desktop_input"], "off");
        screen_save(&mut ctx, &json!({})).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn costs_json_names_the_savings_of_today_month_and_total() {
        let (mut ctx, dir) = temp_ctx("costs-saved");
        ctx.cfg["eur_per_usd"] = json!(1.0);
        ctx.cfg["prices"] = json!({"opus": [4.0, 20.0], "deepseek-chat": [0.25, 1.0]});
        ctx.cfg["main"] = json!({"kind": "claude-cli", "model": "opus"});
        assert_eq!(costs_json(&ctx)["today_saved_eur"].as_f64(), Some(0.0));
        // An older month counts in the total only: 1M cache reads at 0.05 of the input price save 3.8.
        std::fs::write(ctx.root.join("usage.json"), json!({
            "models": {"lead|opus": {"role": "lead", "model": "opus", "calls": 1, "in": 0, "out": 0, "cache_read": 1_000_000}},
            "months": {"2001-01": {"models": {"lead|opus": {"role": "lead", "model": "opus", "calls": 1, "in": 0, "out": 0, "cache_read": 1_000_000}}}}
        }).to_string()).unwrap();
        cost::record(&ctx, "worker", "deepseek-chat", 1_000_000, 0);
        let snap = costs_json(&ctx);
        for (key, want) in [("today_saved_eur", 3.75), ("today_routing_saved_eur", 3.75), ("today_cache_saved_eur", 0.0),
                            ("month_saved_eur", 3.75), ("total_saved_eur", 7.55), ("total_cache_saved_eur", 3.8)] {
            assert!((snap[key].as_f64().unwrap() - want).abs() < 1e-9, "{key}: {snap}");
        }
        ctx.cfg["prices"] = json!({});
        assert_eq!(costs_json(&ctx)["total_saved_eur"].as_f64(), Some(0.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn costs_json_includes_today_eur() {
        let (mut ctx, dir) = temp_ctx("costs-today");
        ctx.cfg["eur_per_usd"] = json!(1.0);
        assert_eq!(costs_json(&ctx)["today_eur"].as_f64(), Some(0.0));
        // Seed yesterday so total_eur > today_eur.
        let yesterday = crate::sessions::stamp(cost::now().saturating_sub(86_400)).chars().take(10).collect::<String>();
        std::fs::write(
            ctx.root.join("usage.json"),
            json!({
                "models": {
                    "lead|claude-sonnet-5": {"role": "lead", "model": "claude-sonnet-5", "calls": 1, "in": 1_000_000, "out": 0}
                },
                "days": {
                    yesterday: {
                        "models": {
                            "lead|claude-sonnet-5": {"role": "lead", "model": "claude-sonnet-5", "calls": 1, "in": 1_000_000, "out": 0}
                        }
                    }
                }
            }).to_string(),
        ).unwrap();
        cost::record(&ctx, "lead", "deepseek-v4.1-flash", 1_000_000, 1_000_000);
        let snap = costs_json(&ctx);
        assert!((snap["today_eur"].as_f64().unwrap() - 0.75).abs() < 1e-9, "{}", snap);
        assert!((snap["total_eur"].as_f64().unwrap() - 2.75).abs() < 1e-9, "{}", snap);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
