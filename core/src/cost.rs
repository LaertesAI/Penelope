//! What a session costs, in euro.
//!
//! Every model call adds its tokens to `.penelope/usage.json`, under the role and the model that spent them. The price
//! table in `config.json` names dollars per million tokens; a model without a price is counted and marked, never
//! guessed. The rate `eur_per_usd` turns dollars into euro.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;

/// How many days of per-day rows `usage.json` keeps.
const DAYS_KEPT: usize = 62;
/// Rows of this many runs stay in usage.json.
const RUNS_KEPT: usize = 40;

/// Parallel clusters add their rows at the same time; one writer at a time keeps usage.json readable.
static USAGE_LOCK: Mutex<()> = Mutex::new(());

/// The step meter of a workflow run: every booked call of the block appends one JSON line to `file` under `key`,
/// so a step and its run measure themselves and never the whole folder. Like `ask::with_origin`, a helper thread
/// takes it over with `adopt_meter`.
#[derive(Clone)]
pub struct Meter {
    pub file: PathBuf,
    pub key: String,
}

thread_local! { static METER: std::cell::RefCell<Option<Meter>> = const { std::cell::RefCell::new(None) }; }

/// Runs a block with this meter.
pub fn with_meter<T>(meter: Meter, f: impl FnOnce() -> T) -> T {
    let before = METER.with(|s| s.borrow_mut().replace(meter));
    let out = f();
    METER.with(|s| *s.borrow_mut() = before);
    out
}

/// The meter of this thread. Empty outside a metered block.
pub fn meter() -> Option<Meter> {
    METER.with(|s| s.borrow().clone())
}

/// A helper thread takes the meter of the turn over, like `ask::adopt_origin`.
pub fn adopt_meter(meter: Option<Meter>) {
    METER.with(|s| *s.borrow_mut() = meter);
}

fn key(role: &str, model: &str) -> String {
    format!("{}|{}", role, model)
}

pub fn record(ctx: &Ctx, role: &str, model: &str, tokens_in: u64, tokens_out: u64) {
    record_cached(ctx, role, model, tokens_in, tokens_out, 0, 0);
}

/// Like `record`, with the cache counts of the provider. `cached` is the part of `tokens_in` that the provider served
/// from its prompt cache (DeepSeek `prompt_cache_hit_tokens`, OpenAI `cached_tokens`). `cache_read` is a cache read that
/// `tokens_in` does not contain (the claude command reports `cache_read_input_tokens` apart from `input_tokens`).
pub fn record_cached(ctx: &Ctx, role: &str, model: &str, tokens_in: u64, tokens_out: u64, cached: u64, cache_read: u64) {
    book(ctx, role, model, tokens_in, tokens_out, cached, cache_read, 0);
}

/// Books the usage of one result of the claude command and returns input (cache writes included), output and cache reads.
/// A write costs more than input: 1.25 times for a cache of 5 minutes, twice for one of an hour. The part above 1 goes
/// into `write_extra` as input tokens, so the token counts stay true and the price does too.
pub fn record_claude(ctx: &Ctx, role: &str, model: &str, usage: &Value) -> (u64, u64, u64) {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let written = n(&usage["cache_creation_input_tokens"]);
    let hour = n(&usage["cache_creation"]["ephemeral_1h_input_tokens"]).min(written);
    let (tokens_in, out, read) = (n(&usage["input_tokens"]) + written, n(&usage["output_tokens"]), n(&usage["cache_read_input_tokens"]));
    book(ctx, role, model, tokens_in, out, 0, read, hour + (written - hour) / 4);
    (tokens_in, out, read)
}

#[allow(clippy::too_many_arguments)]
fn book(ctx: &Ctx, role: &str, model: &str, tokens_in: u64, tokens_out: u64, cached: u64, cache_read: u64, write_extra: u64) {
    if model.is_empty() || (tokens_in == 0 && tokens_out == 0 && cache_read == 0) {
        return;
    }
    let add = |e: &mut Value| {
        let sum = |k: &str, more: u64| e[k].as_u64().unwrap_or(0) + more;
        let mut row = json!({"role": role, "model": model, "calls": sum("calls", 1), "in": sum("in", tokens_in), "out": sum("out", tokens_out),
                             "cached": sum("cached", cached), "cache_read": sum("cache_read", cache_read)});
        if sum("write_extra", write_extra) > 0 { row["write_extra"] = json!(sum("write_extra", write_extra)); }
        *e = row;
    };
    let _guard = USAGE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !ctx.root.is_dir() {
        return;
    }
    let Ok(_lock) = crate::fslock::Lock::take(&ctx.root, "usage.lock") else {
        return;
    };
    let path = ctx.root.join("usage.json");
    let mut v: Value = fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"models": {}}));
    if !v["models"].is_object() {
        v["models"] = json!({});
    }
    let e = &mut v["models"][key(role, model)];
    add(e);
    let month = today().chars().take(7).collect::<String>();
    if !v["months"].is_object() { v["months"] = json!({}); }
    let me = &mut v["months"][&month]["models"][key(role, model)];
    add(me);
    // One row per day, so an app can show today. Rows older than DAYS_KEPT days are dropped.
    let day = today();
    if !v["days"].is_object() { v["days"] = json!({}); }
    let de = &mut v["days"][&day]["models"][key(role, model)];
    add(de);
    if let Some(days) = v["days"].as_object_mut() {
        while days.len() > DAYS_KEPT {
            let Some(oldest) = days.keys().min().cloned() else { break };
            days.remove(&oldest);
        }
    }
    // Several sessions of one window book into the same folder at the same time: each named run has its own rows.
    let run = crate::ask::origin();
    if !run.is_empty() {
        if !v["runs"].is_object() { v["runs"] = json!({}); }
        let r = &mut v["runs"][&run];
        r["at"] = json!(now());
        let re = &mut r["models"][key(role, model)];
        add(re);
        if let Some(runs) = v["runs"].as_object_mut() {
            while runs.len() > RUNS_KEPT {
                let Some(oldest) = runs.iter().filter(|(k, _)| **k != run).min_by_key(|(_, r)| r["at"].as_u64().unwrap_or(0)).map(|(k, _)| k.clone()) else { break };
                runs.remove(&oldest);
            }
        }
    }
    // The step meter of a workflow: one line per call, priced like `euro_of_row`. A failing append never breaks the call.
    if let Some(m) = meter() {
        let row = json!({"model": model, "in": tokens_in, "out": tokens_out, "cached": cached,
                         "cache_read": cache_read, "write_extra": write_extra});
        let line = json!({"key": m.key, "role": role, "model": model, "in": tokens_in, "out": tokens_out,
                          "cached": cached, "cache_read": cache_read, "write_extra": write_extra,
                          "eur": euro_of_row(ctx, &row).unwrap_or(0.0), "at": now()});
        if let Ok(text) = serde_json::to_string(&line) {
            if let Some(dir) = m.file.parent() {
                let _ = fs::create_dir_all(dir);
            }
            if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&m.file) {
                let _ = writeln!(f, "{text}");
            }
        }
    }
    if let Ok(text) = serde_json::to_string_pretty(&v) {
        let _ = crate::fslock::write_atomic(&path, text.as_bytes());
    }
}

/// Reads `usage.json`, lets `f` change it and writes it back, under the same lock as `record`.
pub fn update(ctx: &Ctx, f: impl FnOnce(&mut Value)) {
    if !ctx.root.is_dir() {
        return;
    }
    let _guard = USAGE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(_lock) = crate::fslock::Lock::take(&ctx.root, "usage.lock") else {
        return;
    };
    let path = ctx.root.join("usage.json");
    let mut v: Value = fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"models": {}}));
    f(&mut v);
    if let Ok(text) = serde_json::to_string_pretty(&v) {
        let _ = crate::fslock::write_atomic(&path, text.as_bytes());
    }
}

pub(crate) fn price(ctx: &Ctx, model: &str) -> Option<(f64, f64)> {
    let table = ctx.cfg["prices"].as_object()?;
    let lower = model.to_lowercase();
    let mut best: Option<(usize, f64, f64)> = None;
    for (name, p) in table {
        if !lower.contains(&name.to_lowercase()) {
            continue;
        }
        let (Some(i), Some(o)) = (p[0].as_f64(), p[1].as_f64()) else { continue };
        if best.map(|(l, _, _)| name.len() > l).unwrap_or(true) {
            best = Some((name.len(), i, o));
        }
    }
    best.map(|(_, i, o)| (i, o))
}

/// The price of a cache read as a part of the input price. Anthropic list, read 2026-12-23: 0.05 for Opus and Sonnet
/// 5.5 and 5.6, 0.025 for Fable 5.1 and 5.2. DeepSeek list, read 2026-12-26: 0.003 of 0.15 dollars for flash, 0.022 of
/// 0.66 for pro. Read 2026-12-30: Muse Ember 0.002 of 0.07, Muse Spark 0.002 of 0.10, GLM 5.4 0.26 of 1.40, GPT-6 Luna
/// 0.01 of 0.10. The other OpenAI and Azure models take a half. 0.1 for every other model (Qwen4 Max: not in its list).
pub fn cache_read_factor(model: &str) -> f64 {
    let m = model.to_lowercase();
    for (name, factor) in [("muse-ember-1.1", 0.002 / 0.07), ("muse-spark-1.3", 0.02), ("glm-5.4", 0.26 / 1.4), ("gpt-6-luna", 0.1)] {
        if m.contains(name) { return factor; }
    }
    if m.contains("deepseek") { return if m.contains("pro") { 1.0 / 30.0 } else { 0.02 }; }
    if booked_share(model) == 2 { return 0.5; }
    let any = |names: &[&str]| names.iter().any(|n| m.contains(n));
    // `opus` and `sonnet` alone are what the claude command calls its newest ones.
    if any(&["opus-5-5", "opus-5-6", "sonnet-5-5", "sonnet-5-6"]) || m == "opus" || m == "sonnet" { 0.05 } else if any(&["fable-5-1", "fable-5-2"]) { 0.025 } else { 0.1 }
}

/// `in` of an API row holds a cache read divided by this (`llm::Usage::billed_in`): 2 for OpenAI, 10 for the others. It is
/// the way rows are stored and stays the same when a price changes. `row_eur` puts the real price on top.
fn booked_share(model: &str) -> u64 {
    if crate::llm::model_uses_half_cache_rate(&json!({"kind": "openai", "model": model})) { 2 } else { 10 }
}

/// Books the usage of one tool loop with its cache reads.
pub fn record_usage(ctx: &Ctx, role: &str, model: &str, usage: &crate::llm::Usage) {
    record_cached(ctx, role, model, usage.billed_in(), usage.tokens_out, usage.cache_read_in, 0);
}

/// The euro of one tool loop: cache reads at the price of the model, cache writes at 1.25 times the input. 0 without a price.
pub fn euro_of(ctx: &Ctx, model: &str, usage: &crate::llm::Usage) -> f64 {
    let fresh = usage.tokens_in.saturating_sub(usage.cache_read_in + usage.cache_write_in);
    euro_for_cached(ctx, model, fresh + usage.cache_write_in * 5 / 4, usage.tokens_out, usage.cache_read_in)
}

/// The euro of one row of `usage.json`. `None` when its model has no price.
pub fn euro_of_row(ctx: &Ctx, row: &Value) -> Option<f64> {
    row_eur(ctx, row, ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92))
}

/// Euro of one usage row: input, output, cache-read tokens and the extra price of cache writes at the prices in config.json. `None` without a price.
fn row_eur(ctx: &Ctx, e: &Value, rate: f64) -> Option<f64> {
    let (i, o) = price(ctx, e["model"].as_str().unwrap_or(""))?;
    let n = |k: &str| e[k].as_u64().unwrap_or(0) as f64;
    let model = e["model"].as_str().unwrap_or("");
    let factor = ctx.cfg["cache_read_factor"].as_f64().unwrap_or_else(|| cache_read_factor(model));
    // `in` already holds the share of `booked_share` of the cache reads.
    let input = (n("in") + n("write_extra") + n("cache_read") * factor + n("cached") * (factor - 1.0 / booked_share(model) as f64)).max(0.0);
    Some((input * i + n("out") * o) / 1_000_000.0 * rate)
}

/// The calls of these usage rows that no price covers, with the names of their models. Such a row counts 0 euro in every
/// sum, so each view of the costs has to say it. A model on the person's own hardware costs nothing and is no gap.
fn unpriced_of(ctx: &Ctx, models: &Value) -> (u64, Vec<String>) {
    let (mut calls, mut names) = (0, Vec::new());
    for e in models.as_object().into_iter().flat_map(|m| m.values()) {
        let model = e["model"].as_str().unwrap_or("?");
        if price(ctx, model).is_some() || is_local_name(ctx, model) { continue; }
        calls += e["calls"].as_u64().unwrap_or(0);
        if !names.iter().any(|n| n == model) { names.push(model.to_string()); }
    }
    names.sort();
    (calls, names)
}

/// All calls of this folder without a price, and their models.
pub fn unpriced(ctx: &Ctx) -> (u64, Vec<String>) {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    unpriced_of(ctx, &v["models"])
}

/// One row per role and model, then the total. `cost` is in euro, four decimals.
pub fn report(ctx: &Ctx) -> String {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"models": {}}));
    let rate = ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
    let mut rows: Vec<(String, String, u64, u64, u64, Option<f64>)> = Vec::new();
    if let Some(models) = v["models"].as_object() {
        for (_, e) in models {
            let role = e["role"].as_str().unwrap_or("?").to_string();
            let model = e["model"].as_str().unwrap_or("?").to_string();
            let (ci, co) = (e["in"].as_u64().unwrap_or(0), e["out"].as_u64().unwrap_or(0));
            let cost = row_eur(ctx, e, rate);
            rows.push((role, model, e["calls"].as_u64().unwrap_or(0), ci, co, cost));
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut out = format!("{:<10} {:<24} {:>6} {:>10} {:>9} {:>10}\n", "role", "model", "calls", "tokens in", "tokens out", "euro");
    let mut total = 0.0;
    let (unpriced, unknown) = unpriced_of(ctx, &v["models"]);
    for (role, model, calls, ci, co, cost) in &rows {
        total += cost.unwrap_or(0.0);
        out.push_str(&format!("{:<10} {:<24} {:>6} {:>10} {:>9} {:>10}\n", role, model.chars().take(24).collect::<String>(), calls, ci, co,
                              cost.map(|c| format!("{:.4}", c)).unwrap_or_else(|| if is_local_name(ctx, model) { "local" } else { "no price" }.to_string())));
    }
    if rows.is_empty() {
        out.push_str("no model call is counted yet. The first turn writes the first row.\n");
    }
    let budget = ctx.cfg["monthly_budget_eur"].as_f64().unwrap_or(0.0);
    out.push_str(&format!("\ntotal {:.4} EUR at {:.2} EUR per dollar{}.\n", total, rate,
                          if unpriced > 0 { format!(" · {} calls have no price in config.json (prices)", unpriced) } else { String::new() }));
    out.push_str(&format!("this month: {}{}.\n", crate::cost::budget_summary(ctx),
                          if budget > 0.0 { "" } else { " · set a limit with /budget EUR" }));
    if unpriced > 0 {
        out.push_str(&format!("WARNING: {} calls are missing in every euro figure here, their models have no price: {}.\n", unpriced, unknown.join(", ")));
    }
    let saved = saved_summary(ctx);
    if saved["total_saved_eur"].as_f64().unwrap_or(0.0) >= 0.00005 {
        let line = |p: &str| {
            let n = |k: &str| saved[format!("{}_{}", p, k)].as_f64().unwrap_or(0.0);
            format!("{:.4} EUR (cache {:.4}, routing {:.4})", n("saved_eur"), n("cache_saved_eur"), n("routing_saved_eur"))
        };
        out.push_str(&format!("saved today {} · this month {} · total {}.\n", line("today"), line("month"), line("total")));
    }
    out.push_str("Prices are proposals in config.json, not a bill. Set prices per million tokens in dollars: \"prices\": {\"model-name\": [input, output]}.\n");
    out
}

/// The euro one call costs at the prices in config.json. `None` when the model has no price: a hard euro limit cannot
/// stop a model that is not priced, and the caller must not pretend that it can.
pub fn euro_for(ctx: &Ctx, model: &str, tokens_in: u64, tokens_out: u64) -> Option<f64> {
    let (i, o) = price(ctx, model)?;
    let rate = ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
    Some((tokens_in as f64 * i + tokens_out as f64 * o) / 1_000_000.0 * rate)
}

/// The euro one call or turn costs including prompt-cache reads, using the same pricing and `cache_read_factor`
/// as `row_eur`. Returns `0.0` when `model` has no price configured.
pub fn euro_for_cached(ctx: &Ctx, model: &str, uncached_in: u64, out: u64, cache_read: u64) -> f64 {
    let Some((i, o)) = price(ctx, model) else {
        return 0.0;
    };
    let rate = ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
    let factor = ctx.cfg["cache_read_factor"].as_f64().unwrap_or_else(|| cache_read_factor(model));
    (uncached_in as f64 * i + out as f64 * o + cache_read as f64 * i * factor) / 1_000_000.0 * rate
}

/// The limits the person set for single chats with `/limit`, by the name of the run (`ask::with_origin`). They live
/// beside the chat, so a limit can be raised while a turn of that chat runs. `sessions.json` keeps them as `limit_eur`.
static CHAT_LIMITS: Mutex<std::collections::BTreeMap<String, f64>> = Mutex::new(std::collections::BTreeMap::new());

/// Sets the limit of the chat that runs as `run`: 0 is "no limit in this chat", None goes back to the setting.
pub fn set_chat_limit(run: &str, eur: Option<f64>) {
    let mut all = CHAT_LIMITS.lock().unwrap_or_else(|e| e.into_inner());
    match eur.filter(|v| v.is_finite() && *v >= 0.0) {
        Some(v) => { all.insert(run.to_string(), v); }
        None => { all.remove(run); }
    }
}

/// The limit of one chat, None when the person set none for it.
pub fn chat_limit(run: &str) -> Option<f64> {
    CHAT_LIMITS.lock().unwrap_or_else(|e| e.into_inner()).get(run).copied()
}

/// An amount a person typed after `/limit`: `2`, `2,50`, `2.50 €`, `off`. None for anything else.
pub fn parse_limit(text: &str) -> Option<f64> {
    let t = text.trim().to_lowercase();
    if ["off", "none", "no", "aus", "kein", "keins", "ohne", "offen"].contains(&t.as_str()) {
        return Some(0.0);
    }
    let t = t.trim_end_matches("euro").trim_end_matches("eur").trim_end_matches('€').trim().replace(',', ".");
    t.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}

/// The hard limit of one whole session in euro: what `/limit` set for this chat, else the setting. 0 means no limit.
pub fn session_budget(ctx: &Ctx) -> f64 {
    chat_limit(&crate::ask::origin()).unwrap_or_else(|| ctx.cfg["session_budget_eur"].as_f64().unwrap_or(0.0).max(0.0))
}

/// The text of a used-up monthly budget, else `None`. `pending` is the euro of a loop that is not in `usage.json` yet.
pub fn monthly_stop(ctx: &Ctx, pending: f64) -> Option<String> {
    let monthly = ctx.cfg["monthly_budget_eur"].as_f64().unwrap_or(0.0);
    if monthly <= 0.0 {
        return None;
    }
    let spent = month_eur(ctx) + pending;
    if spent < monthly {
        return None;
    }
    Some(format!("BUDGET: the monthly budget is used up: {:.4} of {:.2} EUR (monthly_budget_eur). The turn stops here. \
Raise it with /budget EUR or set \"monthly_budget_eur\" in .penelope/config.json, or set it to 0 for no limit.", spent, monthly))
}

/// A text that stops a chat turn when the monthly or the session budget is used up, else `None`. `pending` is the cost
/// in euro of the tool loop that still runs and is not in `usage.json` yet. `session_before` is the euro total of this
/// folder when the session started. A model without a price adds nothing: the limit cannot stop what it cannot count.
pub fn budget_stop(ctx: &Ctx, pending: f64, session_before: f64) -> Option<String> {
    if let Some(stop) = monthly_stop(ctx, pending) {
        return Some(stop);
    }
    let session = session_budget(ctx);
    if session > 0.0 {
        let spent = (spent_here(ctx) - session_before).max(0.0) + pending;
        if spent >= session {
            return Some(format!("BUDGET: the limit of this chat is used up: {:.4} of {:.2} EUR. \
Raise it with /limit EUR, or /limit off for no limit in this chat. The limit of all chats is the setting \"session_budget_eur\", 0 is no limit.", spent, session));
        }
    }
    None
}

/// `budget_stop` for the tool loop of a turn: the usage of the loop so far is priced with the model of the turn.
pub fn turn_stop(ctx: &Ctx, model: &str, usage: &crate::llm::Usage, session_before: f64) -> Option<String> {
    budget_stop(ctx, euro_of(ctx, model, usage), session_before)
}

/// All tokens in and out of this folder, from the usage file.
pub fn total_tokens(ctx: &Ctx) -> u64 {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"models": {}}));
    v["models"].as_object().map(|m| m.values().map(|e| e["in"].as_u64().unwrap_or(0) + e["out"].as_u64().unwrap_or(0)).sum()).unwrap_or(0)
}

/// The input and output tokens booked so far in this folder, apart.
pub fn total_in_out(ctx: &Ctx) -> (u64, u64) {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"models": {}}));
    v["models"].as_object().map(|m| m.values().fold((0, 0), |(i, o), e| (i + e["in"].as_u64().unwrap_or(0), o + e["out"].as_u64().unwrap_or(0)))).unwrap_or((0, 0))
}

/// The euro spent so far in this folder. A model without a price adds nothing and is counted in `unpriced` by `summary`.
pub fn total_eur(ctx: &Ctx) -> f64 {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"models": {}}));
    let rate = ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
    let mut total = 0.0;
    if let Some(models) = v["models"].as_object() {
        for e in models.values() {
            total += row_eur(ctx, e, rate).unwrap_or(0.0);
        }
    }
    total
}

/// The euro this run has spent: the rows of the named run (`ask::with_origin`), or the whole folder when no run is
/// named. The difference of two calls is the cost of a turn, also while other sessions work in the same folder.
pub fn spent_here(ctx: &Ctx) -> f64 { spent_split(ctx).0 }

/// Billed input + output tokens this named run (`ask::with_origin`) has spent, or the whole folder when no run is
/// named. The difference of two calls belongs to this run alone, also while other chats work in the same folder.
pub fn tokens_here(ctx: &Ctx) -> u64 {
    let run = crate::ask::origin();
    if run.is_empty() { total_tokens(ctx) } else { run_tokens(ctx, &run) }
}

/// The euro spent by one named run in `usage.json["runs"][run]`, or `0.0` when that run has no rows yet.
pub fn run_eur(ctx: &Ctx, run: &str) -> f64 {
    let Some(models) = run_usage_rows(ctx, run) else { return 0.0; };
    let rate = ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
    models.values().map(|e| row_eur(ctx, e, rate).unwrap_or(0.0)).sum()
}

/// The billed input + output tokens of one named run in `usage.json["runs"][run]`, or `0` when it has no rows yet.
pub fn run_tokens(ctx: &Ctx, run: &str) -> u64 {
    let Some(models) = run_usage_rows(ctx, run) else { return 0; };
    models.values().map(|e| e["in"].as_u64().unwrap_or(0) + e["out"].as_u64().unwrap_or(0)).sum()
}

/// The per-model rows of one named run in `usage.json["runs"][run]["models"]`, or `None` when no rows exist yet.
pub fn run_usage_rows(ctx: &Ctx, run: &str) -> Option<serde_json::Map<String, Value>> {
    if run.is_empty() { return None; }
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok())?;
    v["runs"][run]["models"].as_object().cloned()
}

/// `spent_here` and the part of it that the model of the chat did not spend itself: subagents, checkers, summaries.
pub fn spent_split(ctx: &Ctx) -> (f64, f64) {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    let run = crate::ask::origin();
    let rows = if run.is_empty() { &v["models"] } else { &v["runs"][&run]["models"] };
    let (mut all, mut helpers) = (0.0, 0.0);
    for e in rows.as_object().into_iter().flat_map(|m| m.values()) {
        let eur = euro_of_row(ctx, e).unwrap_or(0.0);
        all += eur;
        if e["role"] != "lead" { helpers += eur; }
    }
    (all, helpers)
}

/// The date in the time zone of this computer: "today" ends at midnight of the person, and so does the month.
fn today() -> String { crate::sessions::stamp_local(now()).chars().take(10).collect() }

/// One line for the side panel.
pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Euro spent in the running month, from the monthly rows. Older usage files fall back to the total.
pub fn month_eur(ctx: &Ctx) -> f64 {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"models": {}}));
    let month = today().chars().take(7).collect::<String>();
    let rate = ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
    let Some(models) = v["months"][&month]["models"].as_object() else { return 0.0; };
    let mut total = 0.0;
    for e in models.values() {
        total += row_eur(ctx, e, rate).unwrap_or(0.0);
    }
    total
}

/// The tokens and the euro of one span of time. `fresh` is input that no cache served, so the three counts add up to all
/// tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Span {
    pub fresh: u64,
    pub cached: u64,
    pub out: u64,
    pub eur: f64,
    /// Calls that `eur` leaves out, because their model has no price.
    pub unpriced: u64,
    pub cache_saved: f64,
    pub routing_saved: f64,
}

impl Span {
    pub fn add(&mut self, other: &Span) {
        self.fresh += other.fresh;
        self.cached += other.cached;
        self.out += other.out;
        self.eur += other.eur;
        self.unpriced += other.unpriced;
        self.cache_saved += other.cache_saved;
        self.routing_saved += other.routing_saved;
    }
}

/// Today, this month and everything of `usage.json`, from one read of the file.
pub fn spans(ctx: &Ctx) -> [Span; 3] {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    let (day, month) = (today(), today().chars().take(7).collect::<String>());
    let rate = ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
    [&v["days"][&day]["models"], &v["months"][&month]["models"], &v["models"]].map(|rows| {
        let (cache_saved, routing_saved) = saved_of(ctx, rows);
        let mut span = Span { unpriced: unpriced_of(ctx, rows).0, cache_saved, routing_saved, ..Span::default() };
        for e in rows.as_object().into_iter().flat_map(|m| m.values()) {
            let n = |k: &str| e[k].as_u64().unwrap_or(0);
            // The claude command counts its cache reads apart, in `cache_read`.
            let share = booked_share(e["model"].as_str().unwrap_or(""));
            span.add(&Span { fresh: n("in").saturating_sub(n("cached") / share), cached: n("cached") + n("cache_read"), out: n("out"), eur: row_eur(ctx, e, rate).unwrap_or(0.0), ..Span::default() });
        }
        span
    })
}

/// Euro spent today, from the daily rows. Returns 0.0 when today has no rows yet.
pub fn today_eur(ctx: &Ctx) -> f64 {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"models": {}}));
    let day = today();
    let rate = ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
    let Some(models) = v["days"][&day]["models"].as_object() else { return 0.0; };
    let mut total = 0.0;
    for e in models.values() {
        total += row_eur(ctx, e, rate).unwrap_or(0.0);
    }
    total
}

/// Roles that take work off the main model. A row of another role saved nothing by routing: the main model would not
/// have made that call (`router`), or it is the main model (`lead`). A Triangle run books its workers as `triangle`.
fn is_delegated(role: &str) -> bool {
    matches!(role, "telemach" | "nostos" | "triangle" | "worker" | "weak" | "scout" | "condenser" | "filter")
}

/// True for a model of the settings that runs on the person's own hardware: it has no price and costs 0 euro.
fn is_local_name(ctx: &Ctx, model: &str) -> bool {
    let hit = |v: &Value| v["model"].as_str() == Some(model) && crate::triangle::backend::is_local_model_cfg(v);
    let any = |v: &Value| v.as_object().map(|o| o.values().any(hit)).unwrap_or(false);
    matches!(model, "telemach" | "nostos" | "utis") || hit(&ctx.cfg["main"]) || hit(&ctx.cfg["weak"]) || any(&ctx.cfg["roles"]) || any(&ctx.cfg["triangle"]["slots"])
}

/// The euro the usage rows of one period saved, as (prompt cache, routing). Both are differences of list prices for
/// tokens that were really used; a model without a price saves nothing, and no row counts below zero.
fn saved_of(ctx: &Ctx, models: &Value) -> (f64, f64) {
    let rate = ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
    let main = price(ctx, ctx.cfg["main"]["model"].as_str().unwrap_or(""));
    let (mut cache, mut routing) = (0.0, 0.0);
    for e in models.as_object().into_iter().flat_map(|m| m.values()) {
        let n = |k: &str| e[k].as_u64().unwrap_or(0) as f64;
        let model = e["model"].as_str().unwrap_or("");
        if let Some((input, _)) = price(ctx, model) {
            // The factor of `row_eur`, so cost and saving add up to the full price.
            let read_factor = ctx.cfg["cache_read_factor"].as_f64().unwrap_or_else(|| cache_read_factor(model)).clamp(0.0, 1.0);
            cache += (n("cached") + n("cache_read")) * (1.0 - read_factor) * input / 1_000_000.0 * rate;
        }
        if !is_delegated(e["role"].as_str().unwrap_or("")) {
            continue;
        }
        let own = row_eur(ctx, e, rate).or_else(|| is_local_name(ctx, model).then_some(0.0));
        if let (Some((i, o)), Some(own)) = (main, own) {
            routing += ((n("in") * i + n("out") * o) / 1_000_000.0 * rate - own).max(0.0);
        }
    }
    (cache, routing)
}

/// What the prompt cache and cheaper workers saved today, this month and in total, in euro.
pub fn saved_summary(ctx: &Ctx) -> Value {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    let (day, month) = (today(), today().chars().take(7).collect::<String>());
    let (dc, dr) = saved_of(ctx, &v["days"][&day]["models"]);
    let (mc, mr) = saved_of(ctx, &v["months"][&month]["models"]);
    let (tc, tr) = saved_of(ctx, &v["models"]);
    json!({
        "today_saved_eur": dc + dr, "today_cache_saved_eur": dc, "today_routing_saved_eur": dr,
        "month_saved_eur": mc + mr, "month_cache_saved_eur": mc, "month_routing_saved_eur": mr,
        "total_saved_eur": tc + tr, "total_cache_saved_eur": tc, "total_routing_saved_eur": tr,
    })
}

/// The euro saved today by the prompt cache and by routing.
pub fn today_saved_eur(ctx: &Ctx) -> f64 {
    saved_summary(ctx)["today_saved_eur"].as_f64().unwrap_or(0.0)
}

/// Consumption and the remaining monthly budget, for the side panel.
pub fn budget_summary(ctx: &Ctx) -> String {
    let budget = ctx.cfg["monthly_budget_eur"].as_f64().unwrap_or(0.0);
    let spent = month_eur(ctx);
    let month = today().chars().take(7).collect::<String>();
    if budget <= 0.0 {
        return format!("{:.3} EUR in {}", spent, month);
    }
    format!("{:.3} EUR in {} · {:.2} left of {:.2}", spent, month, (budget - spent).max(0.0), budget)
}

pub fn summary(ctx: &Ctx) -> String {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"models": {}}));
    let rate = ctx.cfg["eur_per_usd"].as_f64().unwrap_or(0.92);
    let (mut total, mut calls) = (0.0, 0u64);
    for e in v["models"].as_object().into_iter().flat_map(|m| m.values()) {
        calls += e["calls"].as_u64().unwrap_or(0);
        total += row_eur(ctx, e, rate).unwrap_or(0.0);
    }
    let gap = |rows: &Value| match unpriced_of(ctx, rows).0 { 0 => String::new(), n => format!(" · {} unpriced", n) };
    if calls == 0 {
        return "no call yet".to_string();
    }
    let budget = ctx.cfg["monthly_budget_eur"].as_f64().unwrap_or(0.0);
    let saved = saved_summary(ctx);
    let saved_text = |key: &str| match saved[key].as_f64().unwrap_or(0.0) {
        s if s >= 0.0005 => format!(" · {:.3} EUR saved", s),
        _ => String::new(),
    };
    if budget > 0.0 {
        let (spent, month) = (month_eur(ctx), today().chars().take(7).collect::<String>());
        return format!("{:.3} EUR in {} · {:.2} left of {:.2}{}{}", spent, month, (budget - spent).max(0.0), budget, gap(&v["months"][&month]["models"]), saved_text("month_saved_eur"));
    }
    format!("{:.3} EUR · {} calls{}{}", total, calls, gap(&v["models"]), saved_text("total_saved_eur"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cache_write_costs_more_than_input_and_the_token_counts_stay_true() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-write-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["prices"] = json!({"opus": [4.0, 20.0]});
        ctx.cfg["eur_per_usd"] = json!(1.0);
        let hour = json!({"input_tokens": 0, "cache_creation_input_tokens": 1_000_000, "cache_creation": {"ephemeral_1h_input_tokens": 1_000_000}});
        assert_eq!(record_claude(&ctx, "lead", "opus", &hour), (1_000_000, 0, 0));
        assert!((total_eur(&ctx) - 8.0).abs() < 1e-9, "an hour costs twice the input: {}", total_eur(&ctx));
        record_claude(&ctx, "lead", "opus", &json!({"cache_creation_input_tokens": 1_000_000, "cache_creation": {"ephemeral_5m_input_tokens": 1_000_000}}));
        assert!((total_eur(&ctx) - 13.0).abs() < 1e-9, "five minutes cost 1.25 times: {}", total_eur(&ctx));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cache_read_costs_what_the_list_of_its_provider_says() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-deepseek-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["prices"] = json!({"deepseek-v4.1-flash": [0.15, 0.6], "gpt-4o": [2.0, 8.0]});
        ctx.cfg["eur_per_usd"] = json!(1.0);
        let usage = |half| crate::llm::Usage { tokens_in: 11_000_000, cache_read_in: 10_000_000, cached: 10_000_000, tokens_out: 1_000_000, cache_read_half: half, ..Default::default() };
        // 1 million new at 0.15, 10 million cached at 0.003, 1 million out at 0.6.
        record_usage(&ctx, "lead", "deepseek-v4.1-flash-1214", &usage(false));
        assert!((total_eur(&ctx) - 0.78).abs() < 1e-9, "{}", total_eur(&ctx));
        assert!((euro_of(&ctx, "deepseek-v4.1-flash-1214", &usage(false)) - 0.78).abs() < 1e-9);
        assert_eq!((spans(&ctx)[0].fresh, spans(&ctx)[0].cached, spans(&ctx)[0].out), (1_000_000, 10_000_000, 1_000_000));
        // OpenAI takes a half: 2 + 10 + 8. What a checker spends is the part of the helpers.
        record_usage(&ctx, "judge", "gpt-4o", &usage(true));
        let (all, helpers) = spent_split(&ctx);
        assert!((all - 20.78).abs() < 1e-9 && (helpers - 20.0).abs() < 1e-9, "{} {}", all, helpers);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_call_adds_a_row_for_today_and_old_days_are_dropped() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-days-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        let old: serde_json::Map<String, Value> = (0..DAYS_KEPT).map(|n| (format!("2000-01-{:02}-{}", n % 28 + 1, n), json!({"models": {}}))).collect();
        fs::write(ctx.root.join("usage.json"), json!({"models": {}, "days": old}).to_string()).unwrap();
        record(&ctx, "lead", "m-1", 10, 5);
        record(&ctx, "lead", "m-1", 1, 1);
        let v: Value = serde_json::from_str(&fs::read_to_string(ctx.root.join("usage.json")).unwrap()).unwrap();
        let today = today();
        let row = &v["days"][&today]["models"]["lead|m-1"];
        assert_eq!((row["calls"].as_u64(), row["in"].as_u64(), row["out"].as_u64()), (Some(2), Some(11), Some(6)), "{}", v);
        assert_eq!(v["days"].as_object().unwrap().len(), DAYS_KEPT, "the oldest day must make room for today");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_runs_in_one_folder_each_see_their_own_cost() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-runs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["prices"] = json!({"m-1": [1.0, 1.0]});
        ctx.cfg["eur_per_usd"] = json!(1.0);
        crate::ask::with_origin("one", || record(&ctx, "lead", "m-1", 1_000_000, 0));
        crate::ask::with_origin("two", || record(&ctx, "lead", "m-1", 3_000_000, 0));
        let one = crate::ask::with_origin("one", || spent_here(&ctx));
        let two = crate::ask::with_origin("two", || spent_here(&ctx));
        assert!((two - 3.0 * one).abs() < 1e-9 && one > 0.0, "{} {}", one, two);
        assert_eq!(crate::ask::with_origin("one", || tokens_here(&ctx)), 1_000_000);
        assert_eq!(crate::ask::with_origin("two", || tokens_here(&ctx)), 3_000_000);
        assert_eq!(run_tokens(&ctx, "one"), 1_000_000);
        assert_eq!(run_tokens(&ctx, "missing"), 0);
        assert!((run_eur(&ctx, "two") - two).abs() < 1e-9);
        assert_eq!(run_eur(&ctx, "missing"), 0.0);
        assert!((spent_here(&ctx) - (one + two)).abs() < 1e-9, "without a run it is the whole folder");
        for i in 0..RUNS_KEPT + 5 {
            crate::ask::with_origin(&format!("r{}", i), || record(&ctx, "lead", "m-1", 1, 0));
        }
        let v: Value = serde_json::from_str(&fs::read_to_string(ctx.root.join("usage.json")).unwrap()).unwrap();
        assert_eq!(v["runs"].as_object().unwrap().len(), RUNS_KEPT);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_unpriced_call_is_counted_and_named_and_a_local_model_is_no_gap() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-unpriced-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["prices"] = json!({"sonnet": [3.0, 15.0]});
        record(&ctx, "lead", "claude-sonnet-5", 1000, 100);
        record(&ctx, "telemach", "telemach", 1000, 100);
        assert_eq!(unpriced(&ctx), (0, vec![]));
        assert!(!report(&ctx).contains("WARNING") && report(&ctx).contains("local"), "{}", report(&ctx));
        record(&ctx, "scout", "mystery-2", 10, 10);
        record(&ctx, "scout", "mystery-1", 10, 10);
        record(&ctx, "judge", "mystery-1", 10, 10);
        assert_eq!(unpriced(&ctx), (3, vec!["mystery-1".to_string(), "mystery-2".to_string()]));
        assert!(report(&ctx).contains("WARNING: 3 calls are missing in every euro figure here, their models have no price: mystery-1, mystery-2."), "{}", report(&ctx));
        assert_eq!(spans(&ctx).map(|s| s.unpriced), [3, 3, 3]);
        let costs = crate::api::costs_json(&ctx);
        assert_eq!((costs["unpriced_calls"].as_u64(), costs["unpriced_models"][0].as_str()), (Some(3), Some("mystery-1")));
        // The gap is told with a monthly budget too: there it hides how much of the budget is left.
        ctx.cfg["monthly_budget_eur"] = json!(10.0);
        assert!(summary(&ctx).contains("3 unpriced"), "{}", summary(&ctx));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_models_of_the_207_unpriced_calls_and_every_worker_have_a_price() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-known-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        for (model, input, output, read) in [("muse-ember-1.1", 0.07, 0.35, 0.002), ("muse-spark-1.3-contributor", 0.1, 0.2, 0.002), ("deepseek-v4-pro", 0.66, 1.98, 0.022),
                                             ("glm-5.4", 1.4, 4.4, 0.26), ("minimax-m3.1-flash", 0.15, 0.6, 0.015), ("gpt-6-luna", 0.1, 0.5, 0.01)] {
            assert_eq!(price(&ctx, model), Some((input, output)), "{}", model);
            assert!((cache_read_factor(model) * input - read).abs() < 1e-9, "cache read of {}", model);
        }
        assert_eq!(price(&ctx, "qwen4-max"), Some((1.5, 4.5)));
        for model in crate::workers::model_names() { assert!(price(&ctx, model).is_some(), "{} has no price", model); }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokens_become_euro_and_an_unknown_model_is_marked_not_guessed() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["prices"] = json!({"sonnet": [3.0, 15.0]});
        ctx.cfg["eur_per_usd"] = json!(0.5);
        record(&ctx, "lead", "claude-sonnet-5", 1_000_000, 100_000);
        record(&ctx, "lead", "claude-sonnet-5", 0, 0);
        record(&ctx, "scout", "mystery-1", 10, 10);
        let text = report(&ctx);
        assert!(text.contains("lead") && text.contains("2.2500") && text.contains("no price"), "{}", text);
        assert!(text.ends_with("Prices are proposals in config.json, not a bill. Set prices per million tokens in dollars: \"prices\": {\"model-name\": [input, output]}.\n"));
        assert!(text.contains("total 2.2500 EUR at 0.50 EUR per dollar · 1 calls have no price"), "{}", text);
        assert!(summary(&ctx).starts_with("2.250 EUR · 2 calls · 1 unpriced"), "{}", summary(&ctx));
        ctx.cfg["monthly_budget_eur"] = json!(10.0);
        assert!(budget_summary(&ctx).contains("left of 10.00"), "{}", budget_summary(&ctx));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn savings_count_cache_and_routing_exactly_and_never_guess() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-saved-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["prices"] = json!({"opus": [4.0, 20.0], "deepseek-chat": [0.25, 1.0], "gpt-9": [2.0, 8.0], "dear": [40.0, 200.0]});
        ctx.cfg["eur_per_usd"] = json!(0.5);
        ctx.cfg["main"] = json!({"kind": "claude-cli", "model": "claude-opus-5-6"});
        let get = |ctx: &Ctx, k: &str| saved_summary(ctx)[k].as_f64().unwrap();
        let is = |got: f64, want: f64| assert!((got - want).abs() < 1e-9, "{got} is not {want}");
        is(today_saved_eur(&ctx), 0.0);
        // 1M cache reads of the main model: 4 USD minus 0.2 USD (factor 0.05) = 3.8 USD = 1.9 EUR. The lead saves nothing by routing.
        record_claude(&ctx, "lead", "claude-opus-5-6", &json!({"input_tokens": 10, "output_tokens": 10, "cache_read_input_tokens": 1_000_000}));
        is(get(&ctx, "today_cache_saved_eur"), 1.9);
        is(get(&ctx, "today_routing_saved_eur"), 0.0);
        // A worker: 1M in and 100k out cost 6 USD on the main model and 0.35 USD here, so 5.65 USD = 2.825 EUR.
        record(&ctx, "telemach", "deepseek-chat", 1_000_000, 100_000);
        is(get(&ctx, "today_routing_saved_eur"), 2.825);
        // OpenAI bills half for a cached token: 1M at 2 USD saves 1 USD = 0.5 EUR.
        record_cached(&ctx, "lead", "gpt-9", 1_000_000, 0, 1_000_000, 0);
        is(get(&ctx, "today_cache_saved_eur"), 2.4);
        for k in ["today", "month", "total"] {
            is(get(&ctx, &format!("{k}_saved_eur")), 5.225);
        }
        // A dearer worker, an unknown model, the router and the lead on a cheap model add nothing.
        record(&ctx, "worker", "dear-1", 1_000_000, 0);
        record_cached(&ctx, "scout", "mystery-1", 1_000_000, 0, 500_000, 500_000);
        record(&ctx, "router", "deepseek-chat", 1_000_000, 0);
        record(&ctx, "lead", "deepseek-chat", 1_000_000, 0);
        is(today_saved_eur(&ctx), 5.225);
        assert!(summary(&ctx).ends_with(" · 5.225 EUR saved"), "{}", summary(&ctx));
        assert!(report(&ctx).contains("saved today 5.2250 EUR (cache 2.4000, routing 2.8250)"), "{}", report(&ctx));
        // A local model costs nothing: 1M in is 4 USD = 2 EUR on the main model.
        record(&ctx, "nostos", "nostos", 1_000_000, 0);
        is(today_saved_eur(&ctx), 7.225);
        // No price for the main model: no routing figure at all.
        ctx.cfg["main"]["model"] = json!("unpriced");
        is(get(&ctx, "total_routing_saved_eur"), 0.0);
        ctx.cfg["prices"] = json!({});
        is(get(&ctx, "total_saved_eur"), 0.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_read_tokens_are_priced_at_the_list_factor_of_the_model() {
        assert_eq!(["claude-opus-5-6", "claude-fable-5-2", "claude-opus-5", "glm-5.3"].map(cache_read_factor), [0.05, 0.025, 0.1, 0.1]);
        let list = crate::config::default_prices();
        assert_eq!(list["claude-opus-5-6"], json!([4.0, 20.0]));
        let dir = std::env::temp_dir().join(format!("penelope-cost-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["prices"] = json!({"sonnet": [2.0, 10.0]});
        ctx.cfg["eur_per_usd"] = json!(1.0);
        // 1M input at 2 USD + 100K output at 10 USD + 10M cache reads at 0.2 USD = 2 + 1 + 2 = 5 USD.
        record_cached(&ctx, "lead", "claude-sonnet-5", 1_000_000, 100_000, 0, 10_000_000);
        assert!((total_eur(&ctx) - 5.0).abs() < 1e-9, "{}", total_eur(&ctx));
        assert!((month_eur(&ctx) - 5.0).abs() < 1e-9);
        ctx.cfg["cache_read_factor"] = json!(0.5);
        assert!((total_eur(&ctx) - 13.0).abs() < 1e-9, "{}", total_eur(&ctx));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_used_up_budget_stops_a_turn_and_names_the_setting_to_raise() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-budget-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["prices"] = json!({"sonnet": [3.0, 15.0]});
        ctx.cfg["eur_per_usd"] = json!(1.0);
        assert!(budget_stop(&ctx, 0.0, 0.0).is_none(), "no limit set");
        record(&ctx, "lead", "claude-sonnet-5", 1_000_000, 0);                        // 3 EUR
        ctx.cfg["monthly_budget_eur"] = json!(3.5);
        assert!(budget_stop(&ctx, 0.0, 0.0).is_none());
        let stop = budget_stop(&ctx, 1.0, 0.0).expect("3 EUR spent and 1 EUR pending is over 3.5");
        assert!(stop.starts_with("BUDGET: the monthly budget") && stop.contains("monthly_budget_eur") && stop.contains("/budget"), "{}", stop);
        // The session limit counts from the total when the session started.
        ctx.cfg["monthly_budget_eur"] = json!(0.0);
        ctx.cfg["session_budget_eur"] = json!(1.0);
        assert!(budget_stop(&ctx, 0.0, 3.0).is_none(), "nothing spent since the session began");
        let usage = crate::llm::Usage { tokens_in: 0, tokens_out: 100_000, steps: 1, max_in: 0, estimated: false, ..Default::default() };                // 1.5 EUR in the running loop
        let stop = turn_stop(&ctx, "claude-sonnet-5", &usage, 3.0).expect("1.5 EUR in the loop is over 1 EUR");
        assert!(stop.starts_with("BUDGET: the limit of this chat") && stop.contains("session_budget_eur") && stop.contains("/limit"), "{}", stop);
        assert!(turn_stop(&ctx, "unpriced-model", &usage, 3.0).is_none(), "a model without a price adds nothing");
        // `/limit` counts for one chat: it wins over the setting, 0 opens this chat, and another chat keeps the setting.
        let run = format!("limit-test-{}", std::process::id());
        crate::ask::with_origin(&run, || {
            set_chat_limit(&run, Some(0.0));
            assert_eq!(session_budget(&ctx), 0.0);
            set_chat_limit(&run, Some(2.5));
            assert_eq!(session_budget(&ctx), 2.5);
        });
        assert_eq!(crate::ask::with_origin("another-chat", || session_budget(&ctx)), 1.0);
        set_chat_limit(&run, None);
        assert_eq!(crate::ask::with_origin(&run, || session_budget(&ctx)), 1.0);
        for (text, value) in [("2", Some(2.0)), ("2,50 €", Some(2.5)), ("0.75 EUR", Some(0.75)), ("aus", Some(0.0)), ("off", Some(0.0)), ("-1", None), ("viel", None), ("", None)] {
            assert_eq!(parse_limit(text), value, "{}", text);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_default_table_prices_older_models_at_their_own_list_price() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-old-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert_eq!(price(&ctx, "claude-haiku-4-5"), Some((1.0, 5.0)));
        assert_eq!(price(&ctx, "claude-sonnet-4-6"), Some((3.0, 15.0)));
        assert_eq!(price(&ctx, "claude-opus-4-8"), Some((5.0, 25.0)));
        assert_eq!(price(&ctx, "claude-opus-4-1"), Some((15.0, 75.0)));
        assert_eq!(price(&ctx, "claude-haiku-5-5"), Some((0.1, 0.5)));
        assert_eq!(price(&ctx, "claude-opus-5-5"), Some((4.0, 20.0)));
        assert_eq!(price(&ctx, "haiku"), Some((0.1, 0.5)), "the bare claude-cli alias names the current Haiku");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn today_eur_sums_only_today_and_prices_deepseek_variants() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-today-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["eur_per_usd"] = json!(1.0);

        // Missing usage.json yields 0.0.
        assert_eq!(today_eur(&ctx), 0.0);

        // Default price table covers DeepSeek variants via longest-substring matching.
        assert_eq!(price(&ctx, "deepseek-v4.1"), Some((0.15, 0.6)));
        assert_eq!(price(&ctx, "deepseek-v4.1-flash"), Some((0.15, 0.6)));
        assert_eq!(price(&ctx, "deepseek-ai/DeepSeek-V4.1-Flash"), Some((0.15, 0.6)));
        assert_eq!(price(&ctx, "deepseek-chat"), Some((0.27, 1.1)));
        assert_eq!(price(&ctx, "deepseek-reasoner"), Some((0.55, 2.19)));
        assert_eq!(price(&ctx, "deepseek-v3"), Some((0.27, 1.1)));

        // Seed a yesterday bucket (must be ignored by today_eur).
        let yesterday = crate::sessions::stamp_local(now().saturating_sub(86_400)).chars().take(10).collect::<String>();
        fs::write(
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
        assert_eq!(today_eur(&ctx), 0.0, "yesterday's usage must not count towards today");

        // Record today's calls across multiple roles/models (API + subagent/scout).
        // 1M in @ 0.15 + 1M out @ 0.60 = 0.75 EUR for deepseek-v4.1-flash
        record(&ctx, "lead", "deepseek-v4.1-flash", 1_000_000, 1_000_000);
        // 1M in @ 0.27 + 0 out = 0.27 EUR for deepseek-chat
        record(&ctx, "scout", "deepseek-chat", 1_000_000, 0);
        assert!((today_eur(&ctx) - 1.02).abs() < 1e-9, "got {}", today_eur(&ctx));
        // Total includes yesterday's 2.0 EUR + today's 1.02 EUR = 3.02 EUR.
        assert!((total_eur(&ctx) - 3.02).abs() < 1e-9, "got {}", total_eur(&ctx));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn euro_for_cached_matches_row_eur_with_cache_read_factor() {
        let dir = std::env::temp_dir().join(format!("penelope-cost-cached-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["eur_per_usd"] = json!(1.0);
        // claude-opus-5-6 has input=4.0, output=20.0 (or config table price), cache_read_factor=0.05
        let (i, o) = price(&ctx, "claude-opus-5-6").unwrap();
        let expected = (1_000_000.0 * i + 500_000.0 * o + 2_000_000.0 * i * 0.05) / 1_000_000.0;
        let got = euro_for_cached(&ctx, "claude-opus-5-6", 1_000_000, 500_000, 2_000_000);
        assert!((got - expected).abs() < 1e-9, "expected {}, got {}", expected, got);
        // Custom cache_read_factor override
        ctx.cfg["cache_read_factor"] = json!(0.25);
        let expected_custom = (1_000_000.0 * i + 2_000_000.0 * i * 0.25) / 1_000_000.0;
        let got_custom = euro_for_cached(&ctx, "claude-opus-5-6", 1_000_000, 0, 2_000_000);
        assert!((got_custom - expected_custom).abs() < 1e-9, "expected {}, got {}", expected_custom, got_custom);
        // Unpriced model returns 0.0
        assert_eq!(euro_for_cached(&ctx, "unknown-unpriced-xyz", 1000, 500, 2000), 0.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_spans_count_every_token_once_and_agree_with_the_euro_sums() {
        let root = std::env::temp_dir().join(format!("penelope-spans-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut cfg = crate::config::default_config();
        cfg["prices"] = json!({"deepseek-v4.1-flash": [1.0, 2.0], "sonnet": [3.0, 15.0]});
        let ctx = Ctx { root: root.clone(), cfg };
        assert_eq!(spans(&ctx), [Span::default(); 3], "no file yet");
        // 177,563 new input and 12,436,928 from the cache, as a turn with DeepSeek books them.
        record_cached(&ctx, "lead", "deepseek-v4.1-flash", 177_563 + 1_243_692, 68_039, 12_436_928, 0);
        record_cached(&ctx, "lead", "sonnet", 1_000, 50, 0, 9_000);
        let [today, month, total] = spans(&ctx);
        assert_eq!((today.fresh, today.cached, today.out), (178_563, 12_445_928, 68_089));
        assert!(today == month && month == total);
        assert!((today.eur - today_eur(&ctx)).abs() < 1e-9 && (total.eur - total_eur(&ctx)).abs() < 1e-9 && today.eur > 0.0);
        let _ = fs::remove_dir_all(&root);
    }
}
