//! The model list of every provider, kept current without a new release.
//!
//! Three sources merge: the built-in table (`providers.rs`), the list a provider reports, and the entries of the
//! person's own config. The reports are fetched in the background at most once per 24 hours and on
//! `penelope models refresh`: Anthropic `GET /v1/models` with paging, OpenAI-compatible `GET /models`, the local lists
//! of Ollama and LM Studio, OpenRouter with its prices. The answer is cached in the home folder with time and source,
//! written atomically. A failed fetch keeps the old list. A model that appears is marked new for 14 days, a model that
//! disappears is marked gone and never removed from the person's config. Embeddings, audio, image and moderation models
//! are left out. Penelope never switches the chosen model by itself; a newer model of the same family comes as a hint.
//! An alias such as `sonnet` always follows the provider, so it is never listed with a version.

use crate::config::Ctx;
use crate::providers;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

const DAY: u64 = 86_400;
/// A fetch is repeated after this many seconds, in the background.
pub const REFETCH_SECS: u64 = DAY;
/// A model counts as new this long after the first fetch that showed it.
pub const NEW_SECS: u64 = 14 * DAY;
/// A model that vanished from the list stays in the cache this long.
const GONE_KEEP_SECS: u64 = 60 * DAY;
/// Seconds a model list request may take.
const TIMEOUT_SECS: u64 = 4;
const MAX_PAGES: usize = 10;

static REFRESHING: AtomicBool = AtomicBool::new(false);

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The cache file in the home folder of Penelope. `_models_dir` in the config moves it (tests).
fn cache_path(ctx: &Ctx) -> std::path::PathBuf {
    let dir = ctx.cfg["_models_dir"].as_str().map(std::path::PathBuf::from).unwrap_or_else(crate::platform::penelope_home);
    dir.join("models-cache.json")
}

fn load(ctx: &Ctx) -> Value {
    std::fs::read_to_string(cache_path(ctx)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"providers": {}}))
}

fn store(ctx: &Ctx, v: &Value) {
    let path = cache_path(ctx);
    if let Some(d) = path.parent() { let _ = std::fs::create_dir_all(d); }
    let _ = crate::fslock::write_atomic(&path, serde_json::to_string_pretty(v).unwrap().as_bytes());
}

/// List prices in USD per MTok from the official documentation of Anthropic, read 2026-12-22 on
/// https://platform.claude.com/docs/en/about-claude/pricing. Exact names only; a name that is not here has no known price.
/// Haiku 5.5 is the price for prompts up to 100,000 tokens (above that 0.5 and 2.5).
pub fn official_price(id: &str) -> Option<(f64, f64)> {
    Some(match id {
        "claude-fable-5-2" => (8.0, 40.0),
        "claude-fable-5-1" | "claude-fable-5" => (10.0, 50.0),
        "claude-opus-5-6" | "claude-opus-5-5" => (4.0, 20.0),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" | "claude-opus-4-5" => (5.0, 25.0),
        "claude-sonnet-5-6" | "claude-sonnet-5-5" | "claude-sonnet-5" => (2.0, 10.0),
        "claude-sonnet-4-6" => (3.0, 15.0),
        "claude-haiku-5-5" => (0.1, 0.5),
        "claude-haiku-4-5" => (1.0, 5.0),
        _ => return None,
    })
}

/// The family and the version numbers of a model id: `claude-sonnet-5-5` is (`claude-sonnet`, [5, 5]).
pub fn family(id: &str) -> (String, Vec<u32>) {
    let id = id.rsplit('/').next().unwrap_or(id).to_lowercase();
    let mut name = Vec::new();
    let mut ver = Vec::new();
    for part in id.split(|c| c == '-' || c == ':') {
        match part.parse::<u32>() {
            Ok(n) if n < 1000 => ver.push(n),
            _ if part.chars().all(|c| c.is_ascii_digit()) => {}              // a date stamp such as 20260301
            _ => if ver.is_empty() { name.push(part.to_string()) } else if part.chars().any(|c| c.is_ascii_digit()) {
                // a part like v4.1 or 5.5: read the numbers
                ver.extend(part.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse::<u32>().ok()));
            },
        }
    }
    (name.join("-"), ver)
}

/// One model of the cache or of a fetch.
#[derive(Clone, Debug)]
struct Entry {
    id: String,
    label: String,
    efforts: Vec<String>,
    price: Option<(f64, f64)>,
    first_seen: u64,
    gone: u64,
}

impl Entry {
    fn to_json(&self) -> Value {
        json!({"id": self.id, "label": self.label, "efforts": self.efforts, "price": self.price.map(|(i, o)| json!([i, o])),
               "first_seen": self.first_seen, "gone": self.gone})
    }

    fn from_json(v: &Value) -> Option<Entry> {
        Some(Entry { id: v["id"].as_str()?.to_string(), label: v["label"].as_str().unwrap_or("").to_string(),
                     efforts: v["efforts"].as_array().map(|a| a.iter().filter_map(|e| e.as_str().map(String::from)).collect()).unwrap_or_default(),
                     price: match (v["price"][0].as_f64(), v["price"][1].as_f64()) { (Some(i), Some(o)) => Some((i, o)), _ => None },
                     first_seen: v["first_seen"].as_u64().unwrap_or(0), gone: v["gone"].as_u64().unwrap_or(0) })
    }
}

/// The base address and the key setting a provider is asked at: the config of a role that uses it, a `models_endpoints`
/// entry, else the table.
fn endpoint(ctx: &Ctx, p: &providers::Provider) -> Value {
    if let Some(e) = ctx.cfg["models_endpoints"].get(p.name).filter(|e| e["base_url"].is_string()) {
        return e.clone();
    }
    for role in ["main", "weak", "scout"] {
        let m = &ctx.cfg[role];
        if providers::of(m).map(|x| x.name == p.name).unwrap_or(false) && same_host(m["base_url"].as_str().unwrap_or(""), p) { return m.clone(); }
    }
    json!({"kind": p.kind, "base_url": p.base, "api_key_env": p.key_env})
}

/// The background fetch sends a key without a question, so a role counts only when it asks the host of the provider
/// table: a project config may name any address for a role. Another host goes into `models_endpoints` of the home config.
fn same_host(base: &str, p: &providers::Provider) -> bool {
    let host = |u: &str| u.split("://").nth(1).unwrap_or("").split(['/', '?', '#']).next().unwrap_or("").to_lowercase();
    base.trim().is_empty() || host(base) == host(p.base) || p.base.contains(providers::WORKSPACE) && host(base).ends_with(".aliyuncs.com")
}

/// True for a provider Penelope fetches from: one with a key, a local server, or one a role or `models_endpoints` names.
fn configured(ctx: &Ctx, p: &providers::Provider) -> bool {
    if matches!(p.kind, "claude-cli" | "laertes") { return false; }
    if ctx.cfg["models_endpoints"].get(p.name).is_some() { return true; }
    if ctx.cfg["models_endpoints_only"].as_bool() == Some(true) { return false; }
    if matches!(p.name, "ollama" | "lmstudio") { return true; }              // a closed port fails at once
    let used = ["main", "weak", "scout"].iter().any(|r| providers::of(&ctx.cfg[*r]).map(|x| x.name == p.name).unwrap_or(false));
    used || providers::connected(p)
}

/// Output the model produces: text only. OpenRouter says it in `architecture`.
fn text_model(item: &Value) -> bool {
    let out = item["architecture"]["output_modalities"].as_array();
    match out {
        Some(a) if !a.is_empty() => a.iter().all(|m| m.as_str() == Some("text")),
        _ => true,
    }
}

fn per_million(v: &Value) -> Option<f64> {
    v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64()).map(|x| (x * 1e6 * 1e4).round() / 1e4)
}

/// One request for a list page. Err holds a short message.
fn get(url: &str, headers: &[(String, String)]) -> Result<Value, String> {
    let mut req = crate::net::agent(TIMEOUT_SECS).get(url);
    for (k, v) in headers { req = req.set(k, v); }
    match req.call() {
        Ok(r) => r.into_json::<Value>().map_err(|e| format!("no JSON: {}", e)),
        Err(ureq::Error::Status(code, r)) => Err(format!("answered {} {}", code, r.status_text())),
        Err(e) => Err(format!("no answer: {}", e)),
    }
}

/// Fetches the chat models of one provider. Returns the entries and the address used.
fn fetch_one(ctx: &Ctx, p: &providers::Provider) -> Result<(Vec<Entry>, String), String> {
    let ep = endpoint(ctx, p);
    let base = ep["base_url"].as_str().filter(|b| !b.trim().is_empty()).unwrap_or(p.base).trim_end_matches('/').to_string();
    if base.is_empty() || base.contains(providers::WORKSPACE) { return Err("no usable address".to_string()); }
    let key = providers::key(&ep);
    let anthropic = p.kind == "anthropic";
    let mut headers: Vec<(String, String)> = Vec::new();
    if !key.is_empty() {
        if anthropic { headers.push(("x-api-key".into(), key)); } else { headers.push(("Authorization".into(), format!("Bearer {}", key))); }
    }
    if anthropic { headers.push(("anthropic-version".into(), crate::llm::ANTHROPIC_VERSION.to_string())); }
    let url0 = if anthropic { if base.ends_with("/v1") { format!("{}/models", base) } else { format!("{}/v1/models", base) } } else { format!("{}/models", base) };
    let mut items: Vec<Value> = Vec::new();
    let mut after = String::new();
    for _ in 0..MAX_PAGES {
        let url = if anthropic { format!("{}?limit=1000{}", url0, if after.is_empty() { String::new() } else { format!("&after_id={}", after) }) } else { url0.clone() };
        let v = get(&url, &headers)?;
        let page = v["data"].as_array().or_else(|| v["models"].as_array()).cloned().ok_or_else(|| "no data list".to_string())?;
        items.extend(page);
        // Only Anthropic pages its list; the others send everything at once.
        if anthropic && v["has_more"].as_bool() == Some(true) && v["last_id"].is_string() { after = v["last_id"].as_str().unwrap_or("").to_string(); } else { break; }
    }
    let mut out: Vec<Entry> = Vec::new();
    for item in items {
        let Some(id) = item["id"].as_str().or_else(|| item["name"].as_str()).or_else(|| item["model"].as_str()).map(|s| s.trim_start_matches("models/").to_string()) else { continue };
        if id.is_empty() || out.iter().any(|e| e.id == id) || !providers::chat_model(p.name, &item, &id) || !text_model(&item) { continue; }
        let label = item["display_name"].as_str().or_else(|| item["name"].as_str().filter(|n| *n != id)).map(String::from)
            .unwrap_or_else(|| providers::known_label(&id).unwrap_or(&id).to_string());
        let price = match (per_million(&item["pricing"]["prompt"]), per_million(&item["pricing"]["completion"])) {
            (Some(i), Some(o)) => Some((i, o)),
            _ => None,
        };
        let efforts: Vec<String> = providers::efforts(p.name, &id).iter().map(|e| e.to_string()).collect();
        out.push(Entry { id, label, efforts, price, first_seen: 0, gone: 0 });
    }
    if out.is_empty() { return Err("no chat model in the list".to_string()); }
    Ok((out, base))
}

/// Merges a fresh fetch into the cached entries: first-seen times stay, new ids get `now` (or 0 on the very first
/// fetch of a provider, so the whole catalog is not "new"), a missing id is marked gone.
fn merge_fetch(prev: &[Entry], fresh: Vec<Entry>, now: u64) -> Vec<Entry> {
    let first_ever = prev.is_empty();
    let mut out: Vec<Entry> = fresh.into_iter().map(|mut e| {
        e.first_seen = prev.iter().find(|p| p.id == e.id).map(|p| p.first_seen).unwrap_or(if first_ever { 0 } else { now });
        e
    }).collect();
    for p in prev {
        if out.iter().any(|e| e.id == p.id) { continue; }
        let gone = if p.gone > 0 { p.gone } else { now };
        if now.saturating_sub(gone) <= GONE_KEEP_SECS { out.push(Entry { gone, ..p.clone() }); }
    }
    out
}

fn provider_entries(cache: &Value, name: &str) -> Vec<Entry> {
    cache["providers"][name]["models"].as_array().map(|a| a.iter().filter_map(Entry::from_json).collect()).unwrap_or_default()
}

/// The aliases the installed claude command accepts, read from its help text (no model call, no login used).
fn cli_aliases() -> Vec<String> {
    let found = crate::config::which("claude").and_then(|bin| std::process::Command::new(bin).arg("--help").stdin(std::process::Stdio::null()).output().ok())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase()).unwrap_or_default();
    ["fable", "opus", "sonnet", "haiku"].iter().filter(|a| found.contains(&format!("'{}'", a)) || **a == "haiku" || **a == "sonnet" || **a == "opus").map(|a| a.to_string()).collect()
}

/// Fetches every configured provider now and writes the cache. Returns the new state with `refreshed` and `errors`.
pub fn refresh(ctx: &Ctx) -> Value {
    let mut cache = load(ctx);
    let t = now();
    let mut done = Vec::new();
    let mut errors = serde_json::Map::new();
    let targets: Vec<&providers::Provider> = providers::TABLE.iter().filter(|p| configured(ctx, p)).collect();
    let results: Vec<(&providers::Provider, Result<(Vec<Entry>, String), String>)> = std::thread::scope(|s| {
        let hs: Vec<_> = targets.iter().map(|p| s.spawn(move || (*p, fetch_one(ctx, p)))).collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    for (p, r) in results {
        let slot = &mut cache["providers"][p.name];
        slot["tried"] = json!(t);
        match r {
            Ok((fresh, source)) => {
                let prev = provider_entries(&json!({"providers": {p.name: slot.clone()}}), p.name);
                let merged = merge_fetch(&prev, fresh, t);
                // The shared list of the model screen follows too.
                let infos: Vec<providers::ModelInfo> = merged.iter().filter(|e| e.gone == 0).map(|e| providers::ModelInfo { id: e.id.clone(), label: e.label.clone(), efforts: e.efforts.clone() }).collect();
                providers::save_models(ctx, p.name, &infos);
                *slot = json!({"at": t, "tried": t, "source": format!("{}/models", source), "error": "", "models": merged.iter().map(Entry::to_json).collect::<Vec<_>>()});
                done.push(p.name.to_string());
            }
            Err(e) => {
                // A local server that is not running is no error to show.
                if matches!(p.name, "ollama" | "lmstudio") && !slot["models"].is_array() { continue; }
                slot["error"] = json!(e);
                errors.insert(p.name.to_string(), json!(e));
            }
        }
    }
    if targets.is_empty() || providers::connected(providers::get("claude-cli").unwrap()) {
        cache["cli_aliases"] = json!(cli_aliases());
    }
    store(ctx, &cache);
    let mut out = state(ctx);
    out["refreshed"] = json!(done);
    out["errors"] = Value::Object(errors);
    out
}

/// Starts a refresh in a thread when the last attempt is older than 24 hours. At most one runs at a time.
pub fn refresh_if_due(ctx: &Ctx) -> bool {
    let cache = load(ctx);
    let t = now();
    let due = providers::TABLE.iter().filter(|p| configured(ctx, p))
        .any(|p| t.saturating_sub(cache["providers"][p.name]["tried"].as_u64().unwrap_or(0)) >= REFETCH_SECS);
    if !due || REFRESHING.swap(true, Ordering::SeqCst) { return false; }
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = refresh(&ctx);
        REFRESHING.store(false, Ordering::SeqCst);
    });
    true
}

fn own_ids(ctx: &Ctx, p: &providers::Provider) -> Vec<String> {
    let mut out = Vec::new();
    for role in ["main", "weak", "scout"] {
        let m = &ctx.cfg[role];
        if providers::of(m).map(|x| x.name == p.name).unwrap_or(false) { if let Some(id) = m["model"].as_str() { out.push(id.to_string()); } }
    }
    if let Some(roles) = ctx.cfg["roles"].as_object() {
        for m in roles.values() { if providers::of(m).map(|x| x.name == p.name).unwrap_or(false) { if let Some(id) = m["model"].as_str() { out.push(id.to_string()); } } }
    }
    if let Some(list) = ctx.cfg["models"][p.name].as_array() { out.extend(list.iter().filter_map(|v| v.as_str().map(String::from))); }
    out.sort();
    out.dedup();
    out
}

/// The merged list of one provider as rows for the desktop.
fn rows(ctx: &Ctx, p: &providers::Provider, cache: &Value, t: u64) -> Vec<Value> {
    let fetched = provider_entries(cache, p.name);
    let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut put = |id: &str, f: &dyn Fn(&mut Value)| {
        if !by_id.contains_key(id) {
            order.push(id.to_string());
            by_id.insert(id.to_string(), json!({"id": id, "label": id, "efforts": [], "builtin": false, "fetched": false, "own": false, "new": false, "gone": false, "alias": false, "price": null, "price_known": false}));
        }
        f(by_id.get_mut(id).unwrap());
    };
    if p.name == "claude-cli" {
        let cached: Vec<String> = load(ctx)["cli_aliases"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let aliases = if cached.is_empty() { vec!["fable".to_string(), "opus".into(), "sonnet".into(), "haiku".into()] } else { cached };
        for a in aliases {
            put(&a, &|r| { r["alias"] = json!(true); r["builtin"] = json!(true); r["label"] = json!(format!("{} (always the current one)", providers::known_label(&a).unwrap_or(&a))); r["efforts"] = json!(providers::efforts("claude-cli", &a)); });
        }
    }
    for m in providers::static_models(p.name) {
        put(&m.id, &|r| { r["builtin"] = json!(true); r["label"] = json!(m.label); r["efforts"] = json!(m.efforts); });
    }
    for e in &fetched {
        put(&e.id, &|r| {
            r["fetched"] = json!(true);
            if r["label"] == r["id"] || !e.label.is_empty() && !r["builtin"].as_bool().unwrap_or(false) { r["label"] = json!(e.label); }
            if r["efforts"].as_array().map(|a| a.is_empty()).unwrap_or(true) { r["efforts"] = json!(e.efforts); }
            r["gone"] = json!(e.gone > 0);
            r["new"] = json!(e.gone == 0 && e.first_seen > 0 && t.saturating_sub(e.first_seen) < NEW_SECS && !r["builtin"].as_bool().unwrap_or(false));
            if let Some((i, o)) = e.price { r["price"] = json!([i, o]); r["price_known"] = json!(true); r["price_source"] = json!("provider list"); }
        });
    }
    for id in own_ids(ctx, p) {
        put(&id, &|r| r["own"] = json!(true));
    }
    for id in &order {
        let r = by_id.get_mut(id).unwrap();
        if let Some((i, o)) = official_price(id) { r["price"] = json!([i, o]); r["price_known"] = json!(true); r["price_source"] = json!("platform.claude.com pricing, 2026-12-22"); }
        if r["label"] == r["id"] { if let Some(l) = providers::known_label(id) { r["label"] = json!(l); } }
    }
    order.into_iter().map(|id| by_id.remove(&id).unwrap()).collect()
}

/// A newer model of the same family than the one a role uses. Aliases and unversioned names are skipped.
fn hints(ctx: &Ctx, listed: &[(String, Vec<Value>)]) -> Vec<Value> {
    let mut out = Vec::new();
    for role in ["main", "weak", "scout"] {
        let m = &ctx.cfg[role];
        let (Some(id), Some(p)) = (m["model"].as_str(), providers::of(m)) else { continue };
        let (fam, ver) = family(id);
        if ver.is_empty() || matches!(id, "sonnet" | "opus" | "haiku" | "fable") { continue; }
        let Some((_, rows)) = listed.iter().find(|(n, _)| n == p.name) else { continue };
        let newer = rows.iter().filter(|r| !r["gone"].as_bool().unwrap_or(false) && !r["alias"].as_bool().unwrap_or(false))
            .filter_map(|r| r["id"].as_str()).filter(|c| { let (f, v) = family(c); f == fam && !v.is_empty() && v > ver })
            .max_by_key(|c| family(c).1);
        if let Some(n) = newer {
            out.push(json!({"role": role, "model": id, "newer": n, "text": format!("{} has a newer model of the same family: {} (now {}). Penelope does not switch by itself.", role, n, id)}));
        }
    }
    out
}

/// The state for the desktop and `penelope models`: every configured provider with its merged list, the hints and the
/// time of the last fetch. A refresh in the background starts when the last one is older than 24 hours.
pub fn state(ctx: &Ctx) -> Value {
    refresh_if_due_quiet(ctx);
    let cache = load(ctx);
    let t = now();
    let mut provs = Vec::new();
    let mut listed: Vec<(String, Vec<Value>)> = Vec::new();
    for p in providers::TABLE {
        let has_cache = cache["providers"][p.name]["models"].is_array();
        let used = !own_ids(ctx, p).is_empty();
        if matches!(p.name, "ollama" | "lmstudio") && !has_cache && !used { continue; }
        if !(configured(ctx, p) || has_cache || used || p.kind == "claude-cli") { continue; }
        let r = rows(ctx, p, &cache, t);
        let c = &cache["providers"][p.name];
        provs.push(json!({"name": p.name, "label": p.label, "kind": p.kind, "fetched_at": c["at"].as_u64().unwrap_or(0), "source": c["source"].as_str().unwrap_or(""),
                          "error": c["error"].as_str().unwrap_or(""), "stale": c["at"].as_u64().map(|a| t.saturating_sub(a) >= REFETCH_SECS).unwrap_or(true), "models": r}));
        listed.push((p.name.to_string(), r));
    }
    json!({"providers": provs, "hints": hints(ctx, &listed), "refreshing": REFRESHING.load(Ordering::SeqCst), "new_days": 14})
}

/// The background start of `state`, off while tests set `_models_dir` without a fetch in mind.
fn refresh_if_due_quiet(ctx: &Ctx) {
    if ctx.cfg["models_auto_refresh"].as_bool() != Some(false) { refresh_if_due(ctx); }
}

/// The text of `penelope models refresh`.
pub fn refresh_text(ctx: &Ctx) -> String {
    let v = refresh(ctx);
    let mut out = format!("refreshed {} provider(s): {}\n", v["refreshed"].as_array().map(|a| a.len()).unwrap_or(0),
                          v["refreshed"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default());
    for (name, e) in v["errors"].as_object().into_iter().flatten() { out.push_str(&format!("  {}: {} (the old list stays)\n", name, e.as_str().unwrap_or(""))); }
    for p in v["providers"].as_array().into_iter().flatten() {
        let new: Vec<&str> = p["models"].as_array().into_iter().flatten().filter(|m| m["new"] == true).filter_map(|m| m["id"].as_str()).collect();
        let gone: Vec<&str> = p["models"].as_array().into_iter().flatten().filter(|m| m["gone"] == true).filter_map(|m| m["id"].as_str()).collect();
        if !new.is_empty() { out.push_str(&format!("  {} new: {}\n", p["name"].as_str().unwrap_or(""), new.join(", "))); }
        if !gone.is_empty() { out.push_str(&format!("  {} gone: {}\n", p["name"].as_str().unwrap_or(""), gone.join(", "))); }
    }
    for h in v["hints"].as_array().into_iter().flatten() { out.push_str(&format!("  hint: {}\n", h["text"].as_str().unwrap_or(""))); }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(name: &str, cfg: Value) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-models-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = cfg;
        cfg["_models_dir"] = json!(root.join("home").to_string_lossy());
        cfg["models_auto_refresh"] = json!(false);
        cfg["models_endpoints_only"] = json!(true);
        Ctx { root, cfg }
    }

    fn page(ids: &[&str], more: Option<&str>) -> (u16, String) {
        let data: Vec<Value> = ids.iter().map(|i| json!({"id": i, "display_name": i, "type": "model"})).collect();
        let mut v = json!({"data": data, "has_more": more.is_some()});
        if let Some(l) = more { v["last_id"] = json!(l); }
        (200, v.to_string())
    }

    fn row<'a>(s: &'a Value, provider: &str, id: &str) -> &'a Value {
        s["providers"].as_array().unwrap().iter().find(|p| p["name"] == provider).unwrap()["models"].as_array().unwrap().iter().find(|m| m["id"] == id).unwrap_or_else(|| panic!("{} missing: {}", id, s))
    }

    #[test]
    fn the_four_current_claude_models_are_everywhere_with_documented_prices() {
        for id in ["claude-fable-5-2", "claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"] {
            assert!(providers::static_models("anthropic").iter().any(|m| m.id == id), "{}", id);
            assert!(official_price(id).is_some() && providers::known_price(id).is_some(), "{}", id);
        }
        assert_eq!(official_price("claude-fable-5-2"), Some((8.0, 40.0)));
        assert_eq!(official_price("claude-opus-5-9"), None, "an unlisted model has no price, not a guess");
        let c = ctx("cli", json!({}));
        let s = state(&c);
        for a in ["fable", "opus", "sonnet", "haiku"] { assert_eq!(row(&s, "claude-cli", a)["alias"], true, "{}", a); }
        assert_eq!(row(&s, "claude-cli", "claude-opus-5-5")["price_known"], true);
    }

    #[test]
    fn families_and_versions_are_read_from_the_id() {
        assert_eq!(family("claude-sonnet-5-5"), ("claude-sonnet".to_string(), vec![5, 5]));
        assert!(family("claude-sonnet-5-6").1 > family("claude-sonnet-5-5").1);
        assert_eq!(family("claude-haiku-4-5-20251001").1, vec![4, 5]);
        assert_eq!(family("sonnet").1, Vec::<u32>::new());
    }

    #[test]
    fn a_fetch_pages_marks_new_and_gone_filters_and_keeps_the_old_list_offline() {
        // anthropic style paging on a local fake: two pages, then a second fetch with changes, then a dead server
        let (a1, seen1) = crate::llm::fake::serve(vec![page(&["claude-sonnet-5-5", "claude-opus-5-5"], Some("claude-opus-5-5")), page(&["claude-haiku-5-5", "text-embedding-x"], None)]);
        let c = ctx("fetch", json!({"models_endpoints": {"anthropic": {"base_url": a1, "api_key_env": ""}}, "main": {"kind": "anthropic", "base_url": "https://api.anthropic.com", "model": "claude-sonnet-5-5"}}));
        let s = refresh(&c);
        assert_eq!(s["errors"], json!({}), "{}", s);
        assert!(seen1.lock().unwrap()[1].path.contains("after_id=claude-opus-5-5"), "{}", seen1.lock().unwrap()[1].path);
        assert_eq!(row(&s, "anthropic", "claude-haiku-5-5")["new"], false, "the first fetch makes nothing new");
        // second fetch: a new model, one gone, an embedding model filtered
        let (a2, _) = crate::llm::fake::serve(vec![page(&["claude-sonnet-5-5", "claude-sonnet-5-6", "claude-haiku-5-5", "claude-embed-1", "text-embedding-3"], None)]);
        let mut c2 = c.clone();
        c2.cfg["models_endpoints"]["anthropic"]["base_url"] = json!(a2);
        let s = refresh(&c2);
        assert_eq!(row(&s, "anthropic", "claude-sonnet-5-6")["new"], true, "{}", s);
        assert_eq!(row(&s, "anthropic", "claude-opus-5-5")["gone"], true, "a vanished model is marked, and a built-in one stays listed");
        assert!(!s.to_string().contains("text-embedding-3"), "embeddings are filtered");
        let hint = s["hints"].as_array().unwrap().iter().find(|h| h["role"] == "main").unwrap();
        assert_eq!((hint["newer"].as_str(), hint["model"].as_str()), (Some("claude-sonnet-5-6"), Some("claude-sonnet-5-5")));
        assert_eq!(c2.cfg["main"]["model"], "claude-sonnet-5-5", "the chosen model never changes by itself");
        // after 14 days the mark is gone
        let mut cache = load(&c2);
        cache["providers"]["anthropic"]["models"].as_array_mut().unwrap().iter_mut().for_each(|m| if m["id"] == "claude-sonnet-5-6" { m["first_seen"] = json!(now() - 15 * DAY); });
        store(&c2, &cache);
        assert_eq!(row(&state(&c2), "anthropic", "claude-sonnet-5-6")["new"], false);
        // offline: the server is gone, the old list stays and the error is shown
        let mut dead = c2.clone();
        dead.cfg["models_endpoints"]["anthropic"]["base_url"] = json!("http://127.0.0.1:9");
        let s = refresh(&dead);
        assert!(s["errors"]["anthropic"].is_string(), "{}", s);
        assert!(row(&s, "anthropic", "claude-sonnet-5-6")["fetched"] == true);
    }

    #[test]
    fn openrouter_prices_come_per_million_and_a_person_entry_stays() {
        let (a, _) = crate::llm::fake::serve(vec![(200, json!({"data": [
            {"id": "vendor/model-a", "name": "Model A", "pricing": {"prompt": "0.000002", "completion": "0.00001"}, "architecture": {"output_modalities": ["text"]}},
            {"id": "vendor/image-b", "name": "Image B", "architecture": {"output_modalities": ["image"]}}]}).to_string())]);
        let c = ctx("or", json!({"models_endpoints": {"openrouter": {"base_url": a, "api_key_env": ""}}, "models": {"openrouter": ["my/own-model"]}}));
        let s = refresh(&c);
        assert_eq!(row(&s, "openrouter", "vendor/model-a")["price"], json!([2.0, 10.0]));
        assert!(!s.to_string().contains("vendor/image-b"));
        assert_eq!(row(&s, "openrouter", "my/own-model")["own"], true);
        assert_eq!(row(&s, "openrouter", "my/own-model")["price_known"], false);
    }

    #[test]
    fn the_cache_is_written_atomically_with_time_and_source_and_the_refetch_waits_a_day() {
        let (a, seen) = crate::llm::fake::serve(vec![(200, json!({"data": [{"id": "qwen3:8b"}]}).to_string())]);
        let c = ctx("ollama", json!({"models_endpoints": {"ollama": {"base_url": a, "api_key_env": ""}}}));
        refresh(&c);
        let file = load(&c);
        assert!(file["providers"]["ollama"]["at"].as_u64().unwrap() > 0 && file["providers"]["ollama"]["source"].as_str().unwrap().ends_with("/models"));
        assert!(!cache_path(&c).with_extension("json.tmp").exists());
        let mut bg = c.clone();
        bg.cfg["models_auto_refresh"] = json!(true);
        assert!(!refresh_if_due(&bg), "a fetch younger than 24 h does not repeat");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}
