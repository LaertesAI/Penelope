//! Which model does a piece of work. Every provider the person is signed in to is a candidate. Of the models that do this
//! kind of work well and are not much slower than the fastest, the cheapest one gets it.
//!
//! A subscription that is not the one of the lead counts a tenth of its list price, the one of Claude three tenths: its tokens are paid already, and the
//! limit of the lead's plan stays free for the lead. The token plan of Alibaba counts a twentieth, also when it is the
//! lead's: its quota is in tokens, and a light model hardly touches it. When a provider fails (quota, key, network), the next one takes the
//! same call, and the failed one rests for a while. Every real call adds to `state/workers.json`: seconds and success.
//!
//! The setting `weak` = `{"model": "auto"}` puts this choice behind every helper: scouts, condensing, titles, judges.

use crate::config::Ctx;
use crate::triangle::backend::{CompletionRequest, CompletionResponse, HttpOpenAiBackend, LtpInferenceBackend};
use crate::triangle::roles::TriangleRole;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Work { Code, Look, Text }

impl Work {
    fn key(self) -> &'static str { match self { Work::Code => "parts", Work::Look => "look", Work::Text => "text" } }
}

#[derive(Clone, Debug)]
pub struct Offer {
    pub provider: &'static str,
    pub label: &'static str,
    pub model: String,
    pub cfg: Value,
    /// Tokens of a subscription.
    pub plan: bool,
    /// Weighted dollars of a typical call: 3,000 tokens in, 1,200 out.
    pub cost: f64,
    /// Seconds of such a call, measured here or by us before a release.
    pub secs: f64,
    pub fail: f64,
    pub strong: bool,
}

impl Offer {
    pub fn name(&self) -> String { format!("{}:{}", self.provider, self.model) }
}

/// The effort of the coding workers and of the strong models: `workers.effort`, one of low, high or max. Anything else,
/// a missing key or a value of another type gives high.
pub fn effort(ctx: &Ctx) -> &'static str {
    match ctx.cfg["workers"]["effort"].as_str().map(|e| e.trim().to_lowercase()).as_deref() {
        Some("low") => "low",
        Some("max") => "max",
        _ => "high",
    }
}

/// The request fields that switch the hidden thinking of a light model off. A light worker gets a finished plan and its
/// result is tested, so the thinking only costs. Measured 24.12.2026 on the task of `workers test`: deepseek-v4.1-flash
/// wrote 1,030 tokens in 8 s instead of 2,900 in 17 s, and 12 of 12 results passed on the first call. The strong
/// models keep their thinking, they get what a light one could not solve. The helpers of `Work::Look` and `Work::Text` get these
/// fields wherever the provider takes them. A coding worker gets them only at `workers.effort` = low: high and max keep its thinking.
fn quick_body(provider: &str, model: &str) -> Option<Value> {
    if !(provider == "opencode" || provider == "deepseek" || provider.starts_with("alibaba")) { return None; }
    if model.starts_with("qwen") { return Some(json!({"enable_thinking": false, "reasoning_effort": "none"})); }
    ["deepseek", "glm", "minimax", "mimo"].iter().any(|m| model.starts_with(m)).then(|| json!({"thinking": {"type": "disabled"}}))
}

/// `quick_body` for a light model of the table, nothing for a strong or unknown one.
pub fn quiet(provider: &str, model: &str) -> Option<Value> {
    MODELS.iter().any(|m| m.0 == model && !m.1).then(|| quick_body(provider, model)).flatten()
}

/// Models that write code or read files for a lead. (model, strong, dollars in, dollars out, seconds, failed share)
/// Prices in the settings win over these. Seconds and failures are the first guess until this PC has its own numbers.
/// The strong ones on 24.12.2026, each repairing a wrong test twice, all 16 right: kimi-k3.1-pro 4 to 5 s,
/// claude-sonnet-5-6 5 to 6 s, qwen4-max 7 to 10 s, deepseek-v4-pro 7 to 41 s, glm-5.4 17 to 74 s.
const MODELS: &[(&str, bool, f64, f64, f64, f64)] = &[
    ("deepseek-v4.1-flash", false, 0.15, 0.6, 6.0, 0.03),
    ("deepseek-flash", false, 0.15, 0.6, 7.0, 0.05),
    ("qwen3.8-flash", false, 0.1, 0.4, 14.0, 0.2),
    ("glm-5.3-flash", false, 0.1, 0.4, 10.0, 0.25),
    ("mimo-v2.6-flash", false, 0.1, 0.3, 25.0, 0.15),
    ("minimax-m3.1-flash", false, 0.15, 0.6, 14.0, 0.2),
    ("claude-haiku-5-5", false, 0.1, 0.5, 9.0, 0.05),
    ("gpt-6-luna", false, 0.25, 1.5, 14.0, 0.25),
    ("deepseek-v4-pro", true, 0.5, 2.0, 45.0, 0.03),
    ("qwen4-max", true, 1.0, 4.0, 18.0, 0.03),
    ("glm-5.4", true, 0.6, 2.4, 60.0, 0.03),
    ("kimi-k3.1-pro", true, 0.6, 2.5, 10.0, 0.03),
    ("claude-sonnet-5-6", true, 2.0, 10.0, 12.0, 0.02),
];

/// The names of all worker models, for the check that each has a price.
#[cfg(test)]
pub(crate) fn model_names() -> impl Iterator<Item = &'static str> { MODELS.iter().map(|m| m.0) }

/// Providers whose tokens belong to a subscription.
const PLANS: &[&str] = &["alibaba-token-plan", "alibaba-coding-plan", "opencode", "laertes", "claude-cli"];
/// A plan with a quota of tokens (Alibaba): a cheap model uses it up slowest.
const TOKEN_PLAN: f64 = 0.05;
/// A plan with a quota in dollars (OpenCode, Laertes).
const OTHER_PLAN: f64 = 0.1;
/// The Claude subscription: its weekly limit is the one the person works with in the claude command too.
const CLAUDE_PLAN: f64 = 0.3;
const LEAD_PLAN: f64 = 0.6;
/// A model that needs more than this times the seconds of the fastest one is left out.
const TOO_SLOW: f64 = 2.5;
const TOO_WRONG: f64 = 0.3;
/// What a failed piece costs the lead in dollars: it reads the files and repairs them itself. Measured on 24.12.2026 with
/// Opus: 0.02 $ and 40 s more than a piece that passed.
const FAILED: f64 = 0.02;
/// What one second of waiting counts against the price.
const SECOND: f64 = 1e-4;

fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

fn stats_path() -> PathBuf { crate::autoroute::state_dir().join("workers.json") }

fn stats() -> Value {
    std::fs::read_to_string(stats_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}))
}

fn change_stats(f: impl FnOnce(&mut Value)) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _one = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = stats_path();
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() { return; }
    let _file = crate::fslock::Lock::take(dir, "workers.lock");
    let mut v = stats();
    f(&mut v);
    let _ = crate::fslock::write_atomic(&path, serde_json::to_string_pretty(&v).unwrap_or_default().as_bytes());
}

/// Guesses count as this many calls, so one bad call moves a model back a little and a few in a row move it out.
const GUESSES: f64 = 6.0;

fn learn(name: &str, key: &str, field: &str, count: &str, value: f64) {
    change_stats(|v| {
        let e = &mut v[name][key];
        let n = e[count].as_f64().unwrap_or(0.0);
        // Old calls fade: the last 20 decide.
        let keep = n.min(19.0);
        e[field] = json!((e[field].as_f64().unwrap_or(value) * keep + value) / (keep + 1.0));
        e[count] = json!(n + 1.0);
    });
}

/// The seconds one call took. A long answer takes long, so the number is for an answer of 4,200 characters; hidden
/// thinking counts as time, because the lead waits for it.
fn pace(name: &str, work: Work, secs: f64, chars: usize) {
    learn(name, work.key(), "secs", "calls", (secs * 4200.0 / (chars.clamp(2000, 40_000) as f64)).min(120.0));
}

/// The share of a model's work that was of no use: 0 for all right, 1 for nothing usable.
pub fn note(name: &str, work: Work, wrong: f64) { learn(name, work.key(), "fail", "n", wrong.clamp(0.0, 1.0)); }

/// The share for a build: a part that stayed wrong counts whole, a part that one more call repaired a tenth.
pub fn wrong_share(o: &crate::triangle::swift::Outcome, parts: usize) -> f64 {
    let left = if o.ok { 0 } else { o.wrong.max(1) };
    (left as f64 + 0.1 * o.repaired.saturating_sub(left) as f64) / parts.max(1) as f64
}

fn resting(stats: &Value, name: &str) -> bool { stats[name]["rest_until"].as_u64().unwrap_or(0) > now() }

/// A new key ends the rest of a provider.
pub fn wake(provider: &str) {
    if stats()[provider].is_object() { change_stats(|v| { if let Some(map) = v.as_object_mut() { map.remove(provider); } }); }
}

/// True for the answer of a provider whose subscription is over: none of its models will answer.
fn over(why: &str) -> bool {
    let low = why.to_lowercase();
    low.contains("subscription") && ["ended", "expired", "inactive", "cancelled", "canceled"].iter().any(|w| low.contains(w))
}

/// The provider an error text names as one whose subscription is over.
pub fn ended(said: &str) -> Option<&'static crate::providers::Provider> {
    if !said.contains(" answered with status 4") || !over(said) { return None; }
    crate::providers::TABLE.iter().filter(|p| !p.base.is_empty() && said.contains(p.base)).max_by_key(|p| p.base.len())
}

/// Every model call reports its error here: a provider whose subscription is over leaves the choice at the first one.
pub fn heard(said: &str) {
    if let Some(p) = ended(said) { rest(&format!("{}:", p.name), said); }
}

/// The label of the provider of `provider:model` when its subscription is over. The model then would only fail again.
pub fn gone(model: &str) -> Option<&'static str> {
    let p = crate::providers::get(model.split_once(':')?.0.trim())?;
    let stats = stats();
    (resting(&stats, p.name) && over(stats[p.name]["why"].as_str().unwrap_or(""))).then_some(p.label)
}

/// The model that takes over an agent whose provider is gone, also when the settings name that provider.
pub fn stand_in(ctx: &Ctx, role: &str) -> Option<String> {
    Some(agent_offer(ctx, role)).filter(|m| !m.is_empty() && gone(m).is_none()).or_else(|| offers(ctx, Work::Code, true).first().map(Offer::name))
}

/// The provider did not answer: it rests, an hour for a quota or key problem, five minutes for everything else. After the
/// end of a subscription the whole provider rests for a day, so its other models are not tried one after the other.
fn rest(name: &str, why: &str) {
    let low = why.to_lowercase();
    if let Some((provider, _)) = name.split_once(':').filter(|_| over(why)) {
        change_stats(|v| {
            v[provider]["rest_until"] = json!(now() + 86_400);
            v[provider]["why"] = json!(why.chars().take(160).collect::<String>());
        });
        return;
    }
    let long = ["quota", "insufficient", "arrear", "401", "402", "403", "unauthorized", "exceeded", "limit reached", "not found", "404"].iter().any(|w| low.contains(w));
    change_stats(|v| {
        v[name]["rest_until"] = json!(now() + if long { 3600 } else { 300 });
        v[name]["why"] = json!(why.chars().take(160).collect::<String>());
    });
}

/// Models the token plan of Alibaba answers, each called on 24.12.2026. The model list of a new PC is still empty.
const ON_TOKEN_PLAN: &[&str] = &["deepseek-v4.1-flash", "qwen3.8-flash", "deepseek-v4-pro", "qwen4-max", "glm-5.4"];

fn served(ctx: &Ctx, provider: &str, model: &str) -> bool {
    (provider == "alibaba-token-plan" && ON_TOKEN_PLAN.contains(&model)) || crate::providers::models(provider).iter().any(|m| m.id == model)
        || crate::providers::cached_models(ctx, provider).iter().any(|m| m.id == model)
        || crate::providers::model_known(provider, model, &[crate::platform::penelope_home()])
}

/// The offers for one kind of work, best first. `strong` asks for the models that take harder work.
pub fn offers(ctx: &Ctx, work: Work, strong: bool) -> Vec<Offer> {
    offers_with(ctx, work, strong, &stats(), &|p| crate::triangle::backend::provider_ready(p))
}

fn offers_with(ctx: &Ctx, work: Work, strong: bool, stats: &Value, ready: &dyn Fn(&crate::providers::Provider) -> bool) -> Vec<Offer> {
    let lead = crate::providers::of(&ctx.cfg["main"]).map(|p| p.name).unwrap_or("claude-cli");
    let cross = crate::triangle::backend::cross_provider_enabled(ctx);
    let never: Vec<&str> = ctx.cfg["workers"]["never"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let mut all: Vec<Offer> = Vec::new();
    for p in crate::providers::TABLE.iter().filter(|p| (cross || p.name == lead) && !never.contains(&p.name)) {
        // A local server is the choice of the person (`triangle.worker_mode`), it never joins on its own.
        if p.base.starts_with("http://localhost") || !ready(p) || resting(stats, p.name) { continue; }
        let plan = PLANS.contains(&p.name);
        for (model, is_strong, pin, pout, secs, fail) in MODELS.iter().filter(|m| m.1 == strong) {
            if never.contains(model) || !served(ctx, p.name, model) { continue; }
            let known = crate::cost::price(ctx, model);
            // Without a list price only a plan is safe: its tokens cost nothing more.
            if known.is_none() && !plan { continue; }
            let (i, o) = known.unwrap_or((*pin, *pout));
            let weight = if !plan { 1.0 } else if p.name.starts_with("alibaba") { TOKEN_PLAN } else if p.name == lead { LEAD_PLAN } else if p.name == "claude-cli" { CLAUDE_PLAN } else { OTHER_PLAN };
            let Ok(mut cfg) = crate::providers::setting(p, Some(model), None, None) else { continue };
            // Coding workers and strong models get `workers.effort` (`high` by default); the fast text/lookup helpers
            // (`Work::Text` / `Work::Look`) stay on `low`.
            let want_effort = if work == Work::Code || *is_strong { effort(ctx) } else { "low" };
            if crate::providers::supports_effort(p.name, model) {
                cfg["effort"] = json!(crate::providers::nearest_effort(p.name, model, want_effort));
            }
            // Thinking goes off for a light model, unless it is a coding worker and the effort is not low.
            if !*is_strong && (work != Work::Code || effort(ctx) == "low") {
                if let Some(body) = quick_body(p.name, model) { cfg["body"] = body; }
            }
            let mut offer = Offer { provider: p.name, label: p.label, model: model.to_string(), cfg, plan, cost: weight * (3000.0 * i + 1200.0 * o) / 1e6, secs: *secs, fail: *fail, strong: *is_strong };
            let own = &stats[offer.name()];
            if resting(stats, &offer.name()) { continue; }
            let e = &own[work.key()];
            // The first guesses against the calls of this PC.
            let (n, calls) = (e["n"].as_f64().unwrap_or(0.0).min(20.0), e["calls"].as_f64().unwrap_or(0.0).min(20.0));
            offer.fail = (offer.fail * GUESSES + e["fail"].as_f64().unwrap_or(0.0) * n) / (GUESSES + n);
            if let Some(s) = e["secs"].as_f64().filter(|_| calls > 0.0) { offer.secs = (offer.secs * 3.0 + s * calls) / (3.0 + calls); }
            all.push(offer);
        }
    }
    let fastest = all.iter().filter(|o| o.fail <= TOO_WRONG).map(|o| o.secs).fold(f64::INFINITY, f64::min);
    let fits = |o: &Offer| o.fail <= TOO_WRONG && o.secs <= fastest * TOO_SLOW;
    let rank = |o: &Offer| o.cost + o.fail * FAILED + o.secs * SECOND;
    all.sort_by(|a, b| fits(b).cmp(&fits(a)).then(rank(a).total_cmp(&rank(b))));
    all
}

/// The setting of the model that gets the next piece of this work.
pub fn best(ctx: &Ctx, work: Work, strong: bool) -> Option<Value> { offers(ctx, work, strong).into_iter().next().map(|o| o.cfg) }

/// The subagent model the person set (`roles.worker`). It beats a model the main agent names, the market and the climb
/// after a failure. None for `auto`, and for a role that has its own model.
pub fn chosen(ctx: &Ctx, role: &str) -> Option<Value> {
    let set = |r: &str| Some(&ctx.cfg["roles"][r]).filter(|v| v["model"].as_str().is_some_and(|m| !m.is_empty()) && !is_auto(v));
    if role != "worker" && set(role).is_some() { return None; }
    set("worker").cloned()
}

/// The model of a started agent when neither the call nor its profile names one: a strong worker model runs a part of
/// the job (`orchestrator`), a light one does a single task. Empty when the person set the small model or the role.
pub fn agent_offer(ctx: &Ctx, role: &str) -> String {
    let lead = matches!(role, "orchestrator" | "lead");
    let slot = if lead { "lead" } else if role == "judge" { "judge" } else { "worker" };
    let set = |r: &str| ctx.cfg["roles"][r]["model"].is_string() && !is_auto(&ctx.cfg["roles"][r]);
    if !is_auto(&ctx.cfg["weak"]) || set(slot) || set(role) { return String::new(); }
    // The lead of a part splits it and hands it out in one call. Measured 24.12.2026 on a package with three modules and
    // their tests: deepseek-v4.1-flash without hidden thinking 24, 27 and 35 s, deepseek-v4-pro 66 and 78 s, all right.
    // A strong model leads when every light one failed too often here, or when the call names it.
    offers(ctx, Work::Code, false).into_iter().find(|o| !lead || o.fail <= TOO_WRONG).map(|o| o.name())
        .or_else(|| offers(ctx, Work::Code, true).first().map(Offer::name)).unwrap_or_default()
}

/// The model the person set for a Triangle slot. `None` for `auto`, an empty slot and a local address: the market picks.
pub fn slot_choice(ctx: &Ctx, slot: &str) -> Option<Value> {
    let v = &ctx.cfg["triangle"]["slots"][slot];
    let text = v.as_str().map(str::trim).unwrap_or("");
    if v.is_object() && !is_auto(v) && v["model"].as_str().map(|m| !m.is_empty()).unwrap_or(false) && !crate::triangle::backend::is_local_model_cfg(v) {
        return Some(v.clone());
    }
    if text.is_empty() || matches!(text, "auto" | "fast" | "cloud:fast") || text.starts_with("local:") || text.starts_with("http") { return None; }
    crate::agents::agent_model(ctx, text).ok()
}

/// True for the setting `auto` of a model slot.
pub fn is_auto(model: &Value) -> bool {
    model.as_str() == Some("auto") || model["model"].as_str() == Some("auto") || model["auto"].as_bool() == Some(true)
}

/// Haiku by its short name: Penelope wrote it into every config file before the setting `auto` existed. A person who picks
/// Haiku in the settings now gets `"pinned": true` with it, and it stays.
fn old_default(model: &Value) -> bool {
    model["kind"].as_str().unwrap_or("claude-cli") == "claude-cli" && model["model"].as_str() == Some("haiku") && model["pinned"].as_bool() != Some(true)
}

/// Puts the best offer in the place of each helper slot that says `auto`: `weak`, `scout` and the roles. The mark `auto`
/// stays, so saving the settings writes `auto` again.
pub fn settle(ctx: &mut Ctx) {
    let open = |v: &Value| is_auto(v) || old_default(v);
    let roles: Vec<String> = ctx.cfg["roles"].as_object().into_iter().flatten().filter(|(k, v)| *k != "lead" && open(v)).map(|(k, _)| k.clone()).collect();
    let (weak, scout) = (open(&ctx.cfg["weak"]), open(&ctx.cfg["scout"]));
    if !weak && !scout && roles.is_empty() { return; }
    let mut cfg = match best(ctx, Work::Look, false) {
        Some(cfg) => cfg,
        None if ctx.cfg["main"].is_object() => ctx.cfg["main"].clone(),
        None => return,
    };
    cfg["auto"] = json!(true);
    if weak {
        // With `route: auto` the small model runs whole steps of the chat, which needs the provider of the main model.
        let home = crate::providers::of(&ctx.cfg["main"]).map(|p| p.name);
        let near = crate::autoroute::is_auto(ctx).then(|| offers(ctx, Work::Look, false).into_iter().find(|o| Some(o.provider) == home)).flatten();
        ctx.cfg["weak"] = match near { Some(o) => { let mut c = o.cfg; c["auto"] = json!(true); c } None => cfg.clone() };
    }
    if scout { ctx.cfg["scout"] = cfg.clone(); }
    for r in roles { ctx.cfg["roles"][r] = cfg.clone(); }
}

/// What the settings file holds for a slot that `settle` filled.
pub fn stored(value: &Value) -> Value {
    if value["auto"].as_bool() == Some(true) { json!({"model": "auto"}) } else { value.clone() }
}

/// The table of `penelope workers`: the order in which the next piece of code is given out, with the numbers behind it.
pub fn table(ctx: &Ctx) -> String {
    let mut out = String::new();
    for (title, strong) in [("Workers for code, first one runs", false), ("Stronger workers for hard pieces", true)] {
        out.push_str(&format!("{}\n", title));
        for o in offers(ctx, Work::Code, strong) {
            out.push_str(&format!("  {:<44} {:<9} {:>7.5} $ weighted  {:>5.1} s  {:>3.0} % failed\n", o.name(), if o.plan { "plan" } else { "per token" }, o.cost, o.secs, o.fail * 100.0));
        }
    }
    let s = stats();
    for (name, e) in s.as_object().into_iter().flatten().filter(|(_, e)| e["rest_until"].as_u64().unwrap_or(0) > now()) {
        out.push_str(&format!("  resting: {} ({})\n", name, e["why"].as_str().unwrap_or("")));
    }
    out
}

/// The stronger workers a lead may name, cheapest first. The light ones are chosen without the lead: with their names in
/// this text a lead on DeepSeek named Haiku four times on 25.12.2026, "cost unknown, haiku probably cheaper", and the
/// parts took 4 to 6 minutes. The order uses the first guesses, so the text stays the same until a provider comes or goes.
pub fn roster(ctx: &Ctx) -> String {
    let all = stats();
    let known: Value = all.as_object().into_iter().flatten().filter(|(k, _)| !k.contains(':')).map(|(k, v)| (k.clone(), v.clone())).collect::<serde_json::Map<_, _>>().into();
    roster_with(ctx, &known, &|p| crate::triangle::backend::provider_ready(p))
}

fn roster_with(ctx: &Ctx, stats: &Value, ready: &dyn Fn(&crate::providers::Provider) -> bool) -> String {
    let strong: Vec<String> = offers_with(ctx, Work::Code, true, stats, ready).iter().take(3).map(Offer::name).collect();
    let own = " Leave model out of triangle_build and agents_spawn: the cheapest model that does the work well is chosen by itself.";
    if strong.is_empty() { own.to_string() } else { format!("{} Only for a piece that failed there name a stronger one: {}.", own, strong.join(", ")) }
}

/// A backend that asks the best offer and moves on to the next one when a provider fails.
pub struct Market<'a> {
    ctx: &'a Ctx,
    work: Work,
    /// A model the lead named: it goes first.
    first: Option<Value>,
    used: Mutex<Vec<String>>,
    /// The stop flag of the turn: the calls run on threads of their own, which do not know it.
    stop: Option<Arc<AtomicBool>>,
}

impl<'a> Market<'a> {
    pub fn new(ctx: &'a Ctx, work: Work, first: Option<Value>) -> Self { Market { ctx, work, first, used: Mutex::new(Vec::new()), stop: crate::modes::current_cancel() } }

    /// The models that answered, each once.
    pub fn used(&self) -> String {
        let u = self.used.lock().unwrap_or_else(|e| e.into_inner());
        if u.is_empty() { "no worker".to_string() } else { u.join(" and ") }
    }

    /// Books the outcome of the model that answered first.
    pub fn outcome(&self, wrong: f64) {
        let first = self.used.lock().unwrap_or_else(|e| e.into_inner()).first().cloned();
        if let Some(name) = first { note(&name, self.work, wrong); }
    }
}

/// One call to one model.
fn call(ctx: &Ctx, cfg: Value, req: &CompletionRequest) -> Result<CompletionResponse, String> {
    let mut one = HttpOpenAiBackend::from_ctx(ctx);
    one.telemach_model = cfg.clone();
    one.cloud_worker_model = cfg;
    let mut answer = one.complete(req);
    // A provider that does not know the switch says so with a 400: the same call goes out without it.
    if matches!(&answer, Err(e) if e.contains("400") && (e.contains("thinking") || e.contains("reasoning"))) && one.telemach_model["body"].is_object() {
        for m in [&mut one.telemach_model, &mut one.cloud_worker_model] { m["body"] = Value::Null; }
        answer = one.complete(req);
    }
    answer
}

/// How long a call may take before the next model gets the same work: twice its usual time and 8 seconds, for a long
/// request more. One call in ten took ten times as long as the others, and the whole build waited for it.
fn patience(secs: f64) -> Duration { Duration::from_secs_f64((secs * 2.0 + 8.0).clamp(15.0, 45.0)) }

/// Asks the models of `line` for the same work: the first one alone, the next one when a model fails or is late. The
/// first answer wins. At most two run at the same time.
fn race(work: Work, line: Vec<(String, Value, f64)>, wait: fn(f64) -> Duration, stop: Option<&AtomicBool>, ask: Arc<dyn Fn(Value) -> Result<CompletionResponse, String> + Send + Sync>) -> Result<(String, CompletionResponse), String> {
    let (tx, rx) = std::sync::mpsc::channel::<(String, f64, Result<CompletionResponse, String>)>();
    let mut open = line.into_iter();
    let (mut running, mut errors) = (Vec::<(String, Instant)>::new(), Vec::new());
    let mut late = Instant::now();
    loop {
        if running.is_empty() || (running.len() < 2 && Instant::now() >= late) {
            match open.next() {
                Some((name, cfg, secs)) => {
                    let (tx, ask, who) = (tx.clone(), ask.clone(), name.clone());
                    std::thread::spawn(move || { let t = Instant::now(); let r = ask(cfg); let _ = tx.send((who, t.elapsed().as_secs_f64(), r)); });
                    running.push((name, Instant::now()));
                    late = Instant::now() + wait(secs);
                }
                None if running.is_empty() => return Err(errors.join("; ")),
                None => late = Instant::now() + Duration::from_secs(3600),
            }
        }
        if stop.map(|s| s.load(Ordering::SeqCst)).unwrap_or(false) { return Err("stopped".to_string()); }
        let Ok((name, secs, answer)) = rx.recv_timeout(Duration::from_millis(100)) else { continue };
        running.retain(|(n, _)| *n != name);
        match answer {
            Ok(r) if !r.text.trim().is_empty() => {
                pace(&name, work, secs, r.text.len());
                for (slow, since) in &running { pace(slow, work, since.elapsed().as_secs_f64(), 4200); }
                return Ok((name, r));
            }
            Ok(_) => { note(&name, work, 1.0); errors.push(format!("{}: empty answer", name)); }
            Err(e) if e == "stopped" => return Err(e),
            Err(e) => { rest(&name, &e); errors.push(format!("{}: {}", name, e.chars().take(200).collect::<String>())); }
        }
    }
}

/// The call of one model as the threads of a race run it.
fn billed(ctx: &Ctx, ask: impl Fn(Value) -> Result<CompletionResponse, String> + Send + Sync + 'static) -> Arc<dyn Fn(Value) -> Result<CompletionResponse, String> + Send + Sync> {
    let to = crate::triangle::backend::BillTo { ctx: ctx.clone(), role: "worker", run: crate::ask::origin() };
    Arc::new(move |cfg| {
        crate::triangle::backend::bill_this_thread(to.clone());
        ask(cfg)
    })
}

impl LtpInferenceBackend for Market<'_> {
    fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
        let strong = req.role == TriangleRole::CloudWorker;
        let mut line: Vec<(String, Value, f64)> = Vec::new();
        if let Some(cfg) = &self.first {
            let p = crate::providers::of(cfg).map(|p| p.name).unwrap_or("custom");
            line.push((format!("{}:{}", p, cfg["model"].as_str().unwrap_or("?")), cfg.clone(), 20.0));
        }
        for o in offers(self.ctx, self.work, strong).into_iter().chain(if strong { offers(self.ctx, self.work, false) } else { Vec::new() }) {
            if !line.iter().any(|(n, _, _)| *n == o.name()) { line.push((o.name(), o.cfg, o.secs)); }
        }
        if line.is_empty() {
            let cfg = if self.ctx.cfg["weak"].is_object() { &self.ctx.cfg["weak"] } else { &self.ctx.cfg["main"] };
            line.push((cfg["model"].as_str().unwrap_or("main").to_string(), cfg.clone(), 20.0));
        }
        line.truncate(4);
        let (ctx, sent) = (self.ctx.clone(), req.clone());
        let (name, r) = race(self.work, line, patience, self.stop.as_deref(), billed(self.ctx, move |cfg| call(&ctx, cfg, &sent)))?;
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        if !used.contains(&name) { used.push(name); }
        Ok(r)
    }
}

/// `penelope workers test`: each offer writes the same small module with its test, and the numbers become its first ones.
/// `repair` gives each offer a finished module whose test expects a wrong number instead, the most common failure of a build.
/// A run with its own request fields or with `repair` leaves the numbers of this PC alone.
pub fn test_all(ctx: &Ctx, strong: bool, only: &str, body: &Value, repair: bool, say: &mut dyn FnMut(String)) {
    let mut list = offers(ctx, Work::Code, strong);
    list.retain(|o| only.is_empty() || o.name().contains(only));
    if body.is_object() { list.iter_mut().for_each(|o| o.cfg["body"] = body.clone()); }
    let count = !body.is_object() && !repair;
    let rows: Vec<String> = std::thread::scope(|s| {
        let running: Vec<_> = list.iter().map(|o| s.spawn(move || test_one(ctx, o, repair, count))).collect();
        running.into_iter().map(|h| h.join().unwrap_or_else(|_| "failed".to_string())).collect()
    });
    rows.into_iter().for_each(|r| say(r));
    crate::triangle::backend::book_claude_cli_usage(ctx, "worker-test");
}

/// Answers the first call with a finished module and a wrong expected value, every later call goes to the model.
struct Broken { model: HttpOpenAiBackend, first: Mutex<bool> }
impl LtpInferenceBackend for Broken {
    fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
        if !std::mem::replace(&mut *self.first.lock().unwrap_or_else(|e| e.into_inner()), false) { return self.model.complete(req); }
        Ok(CompletionResponse { text: BROKEN.to_string(), finish_reason: "stop".into(), in_tokens: 0, out_tokens: 0, latency_ms: 0, is_local: false })
    }
}

fn test_one(ctx: &Ctx, o: &Offer, repair: bool, count: bool) -> String {
    let dir = std::env::temp_dir().join(format!("penelope-worker-test-{}-{}", std::process::id(), o.name().replace([':', '/'], "-")));
    let _ = std::fs::remove_dir_all(&dir);
    if std::fs::create_dir_all(dir.join(".penelope")).is_err() { return format!("{}: no test folder", o.name()); }
    let mut own = ctx.clone();
    own.root = dir.join(".penelope");
    own.cfg["run_policy"] = json!("all");
    own.cfg["edit_policy"] = json!("all");
    let mut one = HttpOpenAiBackend::from_ctx(ctx);
    one.telemach_model = o.cfg.clone();
    one.cloud_worker_model = o.cfg.clone();
    let build = crate::triangle::swift::Build { parts: vec![crate::triangle::swift::Part { task: if repair { BROKEN_TASK } else { TEST_TASK }.to_string(), files: vec![] }], ..Default::default() };
    let one = Broken { model: one, first: Mutex::new(repair) };
    let at = Instant::now();
    let res = crate::triangle::swift::run(&own, &one, &dir, &build);
    let secs = at.elapsed().as_secs_f64();
    let _ = std::fs::remove_dir_all(&dir);
    match res {
        Ok(r) => {
            if count { note(&o.name(), Work::Code, wrong_share(&r, 1)); }
            format!("{:<44} {} {:>5.1} s  {} call{}, {} in, {} out{}", o.name(), if r.ok { "passed" } else { "FAILED" }, secs, r.calls, if r.calls == 1 { "" } else { "s" }, r.tokens_in, r.tokens_out,
                if r.ok { String::new() } else { format!("  {}", r.trouble.lines().next().unwrap_or("")) })
        }
        Err(e) => { if count { rest(&o.name(), &e); } format!("{:<44} no answer  {}", o.name(), e.chars().take(160).collect::<String>()) }
    }
}

const BROKEN_TASK: &str = "Create matrix.py with a class Matrix(rows) for square integer matrices and determinant(), exact for integers of any size \
with the fraction-free Bareiss algorithm, integer division and row swaps for zero pivots. Create test_matrix.py with plain asserts, runnable with python3.";
const BROKEN: &str = "=== FILE matrix.py ===
class Matrix:
    def __init__(self, rows):
        self.rows = [list(r) for r in rows]

    def determinant(self):
        m = [r[:] for r in self.rows]
        n, sign, prev = len(m), 1, 1
        for k in range(n - 1):
            if m[k][k] == 0:
                for i in range(k + 1, n):
                    if m[i][k] != 0:
                        m[k], m[i] = m[i], m[k]
                        sign = -sign
                        break
                else:
                    return 0
            for i in range(k + 1, n):
                for j in range(k + 1, n):
                    m[i][j] = (m[i][j] * m[k][k] - m[i][k] * m[k][j]) // prev
            prev = m[k][k]
        return sign * m[-1][-1]
=== END ===
=== FILE test_matrix.py ===
from matrix import Matrix

assert Matrix([[5]]).determinant() == 5
assert Matrix([[1, 2], [3, 4]]).determinant() == -2
assert Matrix([[1, 2], [2, 4]]).determinant() == 0
assert Matrix([[0, 2, 1], [1, 0, 3], [4, 5, 6]]).determinant() == 1
print('ok')
=== END ===";

const TEST_TASK: &str = "Create ledger.py with a class Ledger: add(account, cents) books an integer amount and raises ValueError for a non-integer or an empty account, \
balance(account) returns the sum (0 for an unknown account), transfer(a, b, cents) moves a positive amount and raises ValueError without changing anything when a would fall below 0, \
statement() returns a list of (account, balance) sorted by balance descending, then by name. Create test_ledger.py with plain asserts for every rule, runnable with python3.";

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(main: Value) -> Ctx {
        let dir = std::env::temp_dir().join(format!("penelope-workers-{}", std::process::id()));
        Ctx { root: dir, cfg: json!({"main": main, "prices": {"haiku": [0.1, 0.5], "deepseek-v4.1-flash": [0.15, 0.6], "sonnet": [2.0, 10.0]}}) }
    }
    fn signed(names: &'static [&'static str]) -> impl Fn(&crate::providers::Provider) -> bool { move |p| names.contains(&p.name) }
    fn claude() -> Value { json!({"kind": "claude-cli", "model": "claude-opus-5-6"}) }

    #[test]
    fn a_second_plan_beats_haiku_on_the_plan_of_the_lead() {
        let c = ctx(claude());
        let alone = offers_with(&c, Work::Code, false, &json!({}), &signed(&["claude-cli"]));
        assert_eq!((alone[0].provider, alone[0].model.as_str()), ("claude-cli", "claude-haiku-5-5"));
        assert!(alone.iter().all(|o| o.model.starts_with("claude-")), "the claude command runs no other models");
        let both = offers_with(&c, Work::Code, false, &json!({}), &signed(&["claude-cli", "opencode"]));
        assert_eq!(both[0].provider, "opencode", "{:?}", both.iter().map(|o| (o.name(), o.cost)).collect::<Vec<_>>());
        assert!(both.iter().any(|o| o.provider == "claude-cli"), "Haiku stays as the next in line");
    }

    fn said(text: &str) -> Result<CompletionResponse, String> {
        Ok(CompletionResponse { text: text.into(), finish_reason: "stop".into(), in_tokens: 1, out_tokens: 1, latency_ms: 1, is_local: false })
    }

    #[test]
    fn the_late_model_of_a_race_is_booked_to_its_own_build() {
        let _lock = crate::triangle::backend::CLI_USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let project = |tag: &str| {
            let dir = std::env::temp_dir().join(format!("penelope-race-{}-{}", tag, std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Ctx { root: dir, cfg: json!({}) }
        };
        let (one, two) = (project("one"), project("two"));
        let (done, late_done) = std::sync::mpsc::channel();
        let done = Mutex::new(done);
        let ask = billed(&one, move |cfg| {
            let slow = cfg == json!("slow");
            std::thread::sleep(Duration::from_millis(if slow { 400 } else { 50 }));
            crate::triangle::backend::note_claude_cli_usage(if slow { "late-model" } else { "fast-model" }, 100, 10, 0);
            if slow { let _ = done.lock().unwrap().send(()); }
            said("x")
        });
        let line = vec![("slow".to_string(), json!("slow"), 1.0), ("fast".to_string(), json!("fast"), 1.0)];
        race(Work::Code, line, |_| Duration::from_millis(10), None, ask).unwrap();
        crate::triangle::backend::book_claude_cli_usage(&one, "worker");
        late_done.recv_timeout(Duration::from_secs(5)).unwrap();
        crate::triangle::backend::book_claude_cli_usage(&two, "worker");
        let booked = |ctx: &Ctx| std::fs::read_to_string(ctx.root.join("usage.json")).unwrap_or_default();
        let first: Value = serde_json::from_str(&booked(&one)).unwrap();
        let calls = |model: &str| first["models"].as_object().unwrap().values().filter(|r| r["model"] == model).map(|r| r["calls"].as_u64().unwrap()).sum::<u64>();
        assert_eq!((calls("fast-model"), calls("late-model")), (1, 1), "{}", first);
        assert!(!booked(&two).contains("-model"), "{}", booked(&two));
    }

    #[test]
    fn a_failed_call_goes_on_at_once_and_a_late_one_gets_company() {
        let _state = crate::cursor::test_state("race"); // an own, empty state folder: the numbers of the calls land there
        let line = |names: &[&str]| names.iter().map(|n| (n.to_string(), json!({"model": n}), 1.0)).collect::<Vec<_>>();
        let ask = |f: fn(&str) -> Result<CompletionResponse, String>| -> Arc<dyn Fn(Value) -> Result<CompletionResponse, String> + Send + Sync> { Arc::new(move |c: Value| f(c["model"].as_str().unwrap())) };
        let at = Instant::now();
        let (name, r) = race(Work::Code, line(&["p:down", "p:up"]), patience, None, ask(|m| if m == "p:down" { Err("quota exceeded".into()) } else { said("ok") })).unwrap();
        assert_eq!((name.as_str(), r.text.as_str()), ("p:up", "ok"));
        assert!(at.elapsed().as_secs() < 5, "a failure waits for nothing");
        let all = race(Work::Code, line(&["p:a", "p:b"]), patience, None, ask(|m| Err(format!("{} is off", m)))).unwrap_err();
        assert!(all.contains("p:a is off") && all.contains("p:b is off"), "{}", all);
        let at = Instant::now();
        let slow = race(Work::Code, line(&["p:slow", "p:fast"]), |_| Duration::from_millis(200), None, ask(|m| { if m == "p:slow" { std::thread::sleep(Duration::from_secs(4)); } said(m) })).unwrap();
        assert!(slow.0 == "p:fast" && at.elapsed().as_secs() < 3, "the late one does not hold the build up");
        let stop = AtomicBool::new(true);
        assert_eq!(race(Work::Code, line(&["p:a"]), patience, Some(&stop), ask(|_| { std::thread::sleep(Duration::from_secs(3)); said("x") })).unwrap_err(), "stopped");
        assert_eq!((patience(5.0), patience(1.0), patience(60.0)), (Duration::from_secs(18), Duration::from_secs(15), Duration::from_secs(45)));
        let numbers = stats();
        assert!(numbers["p:down"]["rest_until"].as_u64().unwrap() > now() && numbers["p:up"]["parts"]["calls"] == json!(1.0), "{}", numbers);
    }

    #[test]
    fn one_bad_call_does_not_throw_a_good_model_out() {
        let c = ctx(claude());
        let ready = signed(&["claude-cli", "opencode", "alibaba-token-plan"]);
        let first = offers_with(&c, Work::Code, false, &json!({}), &ready)[0].name();
        assert_eq!(first, "alibaba-token-plan:deepseek-v4.1-flash");
        let two = json!({first.clone(): {"parts": {"n": 3.0, "fail": 0.67, "calls": 3.0, "secs": 7.0}}});
        let o = offers_with(&c, Work::Code, false, &two, &ready);
        assert!(o.iter().find(|o| o.name() == first).unwrap().fail < TOO_WRONG);
        assert!(offers_with(&c, Work::Code, true, &json!({}), &ready)[0].name().contains("kimi"), "the strong one that repairs fastest");
    }

    #[test]
    fn what_this_pc_measured_moves_a_slow_or_wrong_model_back() {
        let c = ctx(claude());
        let ready = signed(&["claude-cli", "opencode"]);
        let first = offers_with(&c, Work::Code, false, &json!({}), &ready)[0].name();
        let slow = json!({first.clone(): {"parts": {"calls": 20.0, "secs": 90.0, "fail": 0.0}}});
        assert_ne!(offers_with(&c, Work::Code, false, &slow, &ready)[0].name(), first);
        let wrong = json!({first.clone(): {"parts": {"n": 10.0, "calls": 10.0, "secs": 9.0, "fail": 0.8}}});
        assert_ne!(offers_with(&c, Work::Code, false, &wrong, &ready)[0].name(), first);
        assert_eq!(offers_with(&c, Work::Look, false, &wrong, &ready)[0].name(), first, "other work has its own numbers");
        let resting = json!({first.clone(): {"rest_until": now() + 100}});
        assert!(offers_with(&c, Work::Code, false, &resting, &ready).iter().all(|o| o.name() != first));
    }

    #[test]
    fn privacy_mode_and_the_never_list_keep_the_text_at_the_lead_provider() {
        let ready = signed(&["claude-cli", "opencode"]);
        let mut c = ctx(claude());
        c.cfg["privacy"] = json!("pii");
        assert!(offers_with(&c, Work::Code, false, &json!({}), &ready).iter().all(|o| o.provider == "claude-cli"));
        let mut c = ctx(claude());
        c.cfg["workers"] = json!({"never": ["opencode"]});
        assert!(offers_with(&c, Work::Code, false, &json!({}), &ready).iter().all(|o| o.provider == "claude-cli"));
    }

    #[test]
    fn haiku_from_an_old_file_becomes_auto_and_a_pinned_one_stays() {
        let old = json!({"kind": "claude-cli", "model": "haiku", "effort": "high", "label": "Haiku"});
        let mut c = ctx(claude());
        c.cfg["workers"] = json!({"never": ["opencode", "laertes", "alibaba-token-plan"]});
        c.cfg["weak"] = old.clone();
        c.cfg["scout"] = old.clone();
        let mut pinned = old.clone();
        pinned["pinned"] = json!(true);
        c.cfg["roles"] = json!({"judge": pinned.clone(), "worker": {"model": "auto"}});
        settle(&mut c);
        for slot in [&c.cfg["weak"], &c.cfg["scout"], &c.cfg["roles"]["worker"]] { assert_eq!(slot["auto"], true, "{}", slot); }
        assert_eq!(c.cfg["roles"]["judge"], pinned);
    }

    #[test]
    fn with_an_alibaba_plan_deepseek_works_first_and_the_faster_plan_does_the_hard_pieces() {
        let c = ctx(claude());
        let ready = signed(&["claude-cli", "opencode", "alibaba-token-plan"]);
        let light = offers_with(&c, Work::Code, false, &json!({}), &ready);
        assert_eq!(light[0].name(), "alibaba-token-plan:deepseek-v4.1-flash", "{:?}", light.iter().map(Offer::name).collect::<Vec<_>>());
        assert_eq!(light[0].cfg["effort"], json!("high"), "coding workers run at high effort, not low");
        assert!(light[0].cfg["body"].is_null(), "coding workers keep thinking enabled");
        let text_light = offers_with(&c, Work::Text, false, &json!({}), &ready);
        assert_eq!(text_light[0].cfg["effort"], json!("low"));
        assert_eq!(text_light[0].cfg["body"], json!({"thinking": {"type": "disabled"}}));
        let slow = json!({"alibaba-token-plan:deepseek-v4-pro": {"build": {"n": 20.0, "secs": 45.0, "fail": 0.0}}, "opencode:deepseek-v4-pro": {"build": {"n": 20.0, "secs": 20.0, "fail": 0.0}}});
        let strong = offers_with(&c, Work::Code, true, &slow, &ready);
        assert_eq!(strong[0].name(), "opencode:kimi-k3.1-pro", "{:?}", strong.iter().map(Offer::name).collect::<Vec<_>>());
        assert_eq!(strong[0].cfg["effort"], json!("high"));
        assert!(strong[0].cfg["body"].is_null(), "a strong model keeps its thinking");
    }

    #[test]
    fn the_coding_effort_is_high_by_default_and_max_reaches_deepseek_without_a_body() {
        let mut c = ctx(claude());
        let ready = signed(&["claude-cli", "opencode", "alibaba-token-plan"]);
        let light = offers_with(&c, Work::Code, false, &json!({}), &ready);
        assert_eq!(light[0].name(), "alibaba-token-plan:deepseek-v4.1-flash", "{:?}", light.iter().map(Offer::name).collect::<Vec<_>>());
        assert_eq!(light[0].cfg["effort"], json!("high"));
        assert!(light[0].cfg["body"].is_null());
        c.cfg["workers"] = json!({"effort": " MAX "});
        let max = offers_with(&c, Work::Code, false, &json!({}), &ready);
        assert_eq!(max[0].name(), "alibaba-token-plan:deepseek-v4.1-flash");
        assert_eq!(max[0].cfg["effort"], json!("max"));
        assert!(max[0].cfg["body"].is_null(), "max keeps the thinking of a coding worker");
    }

    #[test]
    fn low_effort_switches_the_thinking_off_for_a_light_coding_worker_and_never_for_a_strong_one() {
        let mut c = ctx(claude());
        c.cfg["workers"] = json!({"effort": "low"});
        let ready = signed(&["claude-cli", "opencode", "alibaba-token-plan"]);
        let light = offers_with(&c, Work::Code, false, &json!({}), &ready);
        assert_eq!(light[0].name(), "alibaba-token-plan:deepseek-v4.1-flash");
        assert_eq!(light[0].cfg["effort"], json!("low"));
        assert_eq!(light[0].cfg["body"], json!({"thinking": {"type": "disabled"}}));
        let slow = json!({"alibaba-token-plan:deepseek-v4-pro": {"build": {"n": 20.0, "secs": 45.0, "fail": 0.0}}, "opencode:deepseek-v4-pro": {"build": {"n": 20.0, "secs": 20.0, "fail": 0.0}}});
        let strong = offers_with(&c, Work::Code, true, &slow, &ready);
        assert_eq!(strong[0].name(), "opencode:kimi-k3.1-pro", "{:?}", strong.iter().map(Offer::name).collect::<Vec<_>>());
        assert!(strong[0].cfg["body"].is_null(), "a strong model keeps its thinking at low effort");
    }

    #[test]
    fn text_helpers_stay_on_low_with_thinking_off_even_at_max() {
        let mut c = ctx(claude());
        c.cfg["workers"] = json!({"effort": "max"});
        let ready = signed(&["claude-cli", "opencode", "alibaba-token-plan"]);
        let text = offers_with(&c, Work::Text, false, &json!({}), &ready);
        assert_eq!(text[0].cfg["effort"], json!("low"));
        assert_eq!(text[0].cfg["body"], json!({"thinking": {"type": "disabled"}}));
    }

    #[test]
    fn an_invalid_effort_setting_falls_back_to_high() {
        let mut c = ctx(claude());
        let ready = signed(&["claude-cli", "opencode", "alibaba-token-plan"]);
        for v in [json!("turbo"), json!(5)] {
            c.cfg["workers"] = json!({"effort": v.clone()});
            assert_eq!(effort(&c), "high", "{}", v);
            let light = offers_with(&c, Work::Code, false, &json!({}), &ready);
            assert_eq!(light[0].cfg["effort"], json!("high"), "{}", v);
            assert!(light[0].cfg["body"].is_null(), "{}", v);
        }
    }

    #[test]
    fn a_lead_on_the_token_plan_gets_deepseek_and_never_reads_the_name_of_a_light_model() {
        let c = ctx(json!({"kind": "openai", "base_url": "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1", "model": "deepseek-v4.1-flash-1214"}));
        let ready = signed(&["claude-cli", "alibaba-token-plan"]);
        let measured = json!({"alibaba-token-plan:deepseek-v4.1-flash": {"parts": {"calls": 221.0, "secs": 8.5, "n": 66.0, "fail": 0.057}},
            "claude-cli:claude-haiku-5-5": {"parts": {"calls": 30.0, "secs": 12.9, "n": 10.0, "fail": 0.105}}});
        for stats in [json!({}), measured] {
            let light = offers_with(&c, Work::Code, false, &stats, &ready);
            assert_eq!(light[0].name(), "alibaba-token-plan:deepseek-v4.1-flash", "{:?}", light.iter().map(|o| (o.name(), o.cost, o.secs)).collect::<Vec<_>>());
        }
        let text = roster_with(&c, &json!({}), &signed(&["claude-cli", "opencode", "alibaba-token-plan"]));
        assert!(!text.contains("haiku") && !text.contains("flash"), "{}", text);
        assert!(text.contains("Leave model out") && text.contains("kimi-k3.1-pro"), "{}", text);
    }

    #[test]
    fn a_provider_whose_subscription_is_over_drops_out_with_all_its_models() {
        let why = "https://opencode.ai/zen/go/v1/chat/completions answered with status 403: Your OpenCode Go subscription has ended. Get it back";
        assert!(over(why) && !over("status 429: quota exceeded, your subscription renews on monday") && !over("status 500"));
        let c = ctx(claude());
        let ready = signed(&["claude-cli", "opencode"]);
        let off = json!({"opencode": {"rest_until": now() + 100, "why": why}});
        for strong in [false, true] { assert!(offers_with(&c, Work::Code, strong, &off, &ready).iter().all(|o| o.provider == "claude-cli")); }
        assert!(!roster_with(&c, &off, &ready).contains("opencode:"));
        assert_eq!(ended(&format!("$review · 1 step\nNOT done: {why}")).map(|p| p.name), Some("opencode"));
        assert!(ended("The page says that the subscription has ended.").is_none() && ended(&why.replace("subscription has ended", "key is wrong")).is_none());
        assert!(gone("opencode:kimi-k3.1-pro").is_none());
        heard(why);
        assert!(gone("opencode:kimi-k3.1-pro").is_some() && gone("claude-cli:claude-sonnet-5-6").is_none());
        assert!(stand_in(&c, "judge").is_none_or(|m| !m.starts_with("opencode:")));
        wake("opencode");
        assert!(gone("opencode:kimi-k3.1-pro").is_none(), "a new key ends the rest");
    }

    #[test]
    fn auto_can_be_chosen_and_a_choice_of_haiku_stays() {
        let mut c = ctx(claude());
        c.root = std::env::temp_dir().join(format!("penelope-workers-auto-{}", std::process::id()));
        c.cfg["workers"] = json!({"never": ["opencode", "laertes", "alibaba-token-plan"]});
        let say = |c: &mut Ctx, a: &[&str]| crate::providers::use_provider(c, &a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let disk = |c: &Ctx| serde_json::from_str::<Value>(&std::fs::read_to_string(c.root.join("config.json")).unwrap()).unwrap();
        assert!(say(&mut c, &["claude-cli", "--role", "weak", "--model", "haiku"]).starts_with("set: "));
        assert_eq!(disk(&c)["weak"]["pinned"], true);
        settle(&mut c);
        assert_eq!((c.cfg["weak"]["model"].as_str(), c.cfg["weak"]["auto"].is_null()), (Some("haiku"), true));
        for role in ["weak", "judge"] { assert!(say(&mut c, &["auto", "--role", role]).contains("AUTO"), "{}", role); }
        assert_eq!(disk(&c)["weak"], json!({"model": "auto"}));
        assert_eq!(disk(&c)["roles"]["judge"], json!({"model": "auto"}));
        assert_eq!(c.cfg["weak"]["auto"], true);
        assert!(say(&mut c, &["auto"]).starts_with("NOT set"), "the main model is never automatic");
        let _ = std::fs::remove_dir_all(&c.root);
    }

    #[test]
    fn auto_is_stored_as_auto() {
        assert!(is_auto(&json!("auto")) && is_auto(&json!({"model": "auto"})) && !is_auto(&json!({"model": "haiku"})));
        assert_eq!(stored(&json!({"kind": "openai", "model": "deepseek-v4.1-flash", "auto": true})), json!({"model": "auto"}));
        assert_eq!(stored(&json!({"model": "haiku"})), json!({"model": "haiku"}));
    }
}
