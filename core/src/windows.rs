//! The context window of a model in tokens: one answer for the compaction, the panel, the desktop window and the routing.
//!
//! The first source that knows the model wins: `context_limit` in the settings, the number the provider itself reported on
//! this PC (`state/windows.json`), the open list of models.dev that ships with Penelope (`model-windows.txt`, written by
//! `scripts/model-windows.py`), the family of the name. A model nobody knows gets `route_context_limit`.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

const LIST: &str = include_str!("model-windows.txt");
const SMALLEST: u64 = 1_024;
/// Endings that name another build of the same model.
const BUILDS: &[&str] = &["latest", "preview", "beta", "exp", "fast", "turbo", "thinking", "instruct"];

fn table() -> &'static HashMap<&'static str, u64> {
    static TABLE: OnceLock<HashMap<&'static str, u64>> = OnceLock::new();
    TABLE.get_or_init(|| LIST.lines().filter_map(|l| l.split_once(' ')).filter_map(|(m, n)| Some((m, n.parse().ok()?))).collect())
}

fn path() -> PathBuf { crate::autoroute::state_dir().join("windows.json") }

fn learned() -> Value { std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({})) }

/// Keeps a window a provider named for its model. Writes only when the number is new.
pub fn learn(provider: &str, model: &str, tokens: u64) {
    if provider.is_empty() || model.is_empty() || tokens < SMALLEST { return; }
    let name = format!("{}:{}", provider, model.to_lowercase());
    if learned()[&name] == json!(tokens) { return; }
    let file = path();
    let Some(dir) = file.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() { return; }
    let _one = crate::fslock::Lock::take(dir, "windows.lock");
    let mut all = learned();
    if !all.is_object() { all = json!({}); }
    all[name] = json!(tokens);
    let _ = crate::fslock::write_atomic(&file, all.to_string().as_bytes());
}

/// The claude command reports `contextWindow` for each model of a turn. `asked` is the name in the settings, such as
/// `sonnet`; it stands for the one reported model that has it in its name.
pub fn learn_claude(asked: &str, usage: &Value) {
    let asked = asked.to_lowercase();
    if let Some(n) = usage.as_object().into_iter().flatten().find(|(k, _)| !asked.is_empty() && k.to_lowercase().contains(&asked)).and_then(|(_, v)| v["contextWindow"].as_u64()) {
        learn("claude-cli", &asked, n);
    }
}

/// The window an entry of a provider's model list names. The field has another name at nearly every provider.
pub fn of_entry(entry: &Value) -> Option<u64> {
    [&entry["context_length"], &entry["max_context_length"], &entry["context_window"], &entry["input_token_limit"], &entry["inputTokenLimit"],
     &entry["max_model_len"], &entry["limit"]["context"], &entry["top_provider"]["context_length"]]
        .iter().find_map(|v| v.as_u64()).filter(|n| *n >= SMALLEST)
}

/// The short names of the claude command mean the newest model of the family.
fn full_name(low: &str) -> String {
    let family = ["sonnet", "opus", "haiku", "fable"].into_iter().find(|f| low == *f || low.strip_prefix(f).is_some_and(|r| r.starts_with('[')));
    family.and_then(|f| crate::providers::models("claude-cli").iter().map(|m| m.id).find(|id| id.contains(f))).unwrap_or(low).to_string()
}

/// The window of a model by its name alone.
pub fn by_name(model: &str) -> Option<u64> {
    let low = model.trim().to_lowercase();
    if low.is_empty() { return None; }
    if low.contains("[1m]") { return Some(1_000_000); }
    let low = full_name(&low);
    let name = low.rsplit('/').next().unwrap_or(&low).split([':', '[']).next().unwrap_or("").replace(' ', "-");
    // A dated build of a known model has the known name in front: deepseek-v4.1-flash-1214, qwen4-max-preview.
    let mut part = name.as_str();
    loop {
        if let Some(n) = table().get(part) { return Some(*n); }
        match part.rsplit_once('-') {
            Some((front, end)) if end.starts_with(|c: char| c.is_ascii_digit()) || BUILDS.contains(&end) => part = front,
            _ => return family(&name),
        }
    }
}

/// Models newer than the list, by the family in their name.
fn family(m: &str) -> Option<u64> {
    let has = |names: &[&str]| names.iter().any(|n| m.contains(n));
    if m.contains("deepseek") { return Some(if has(&["v4", "v5", "r2"]) { 1_000_000 } else { 128_000 }); }
    if has(&["claude", "sonnet", "opus", "haiku", "fable"]) { return Some(if has(&["-3", "-4", "claude-2"]) { 200_000 } else { 1_000_000 }); }
    if has(&["gemini", "gpt-4.1"]) { return Some(1_000_000); }
    if has(&["gpt-5", "gpt-6"]) { return Some(400_000); }
    if has(&["llama-4", "llama4"]) { return Some(256_000); }
    if has(&["qwen4"]) { return Some(262_144); }
    if has(&["qwen3", "qwen-2.5", "qwen2.5"]) { return Some(131_072); }
    if has(&["gpt-4o", "mistral-large", "codestral"]) { return Some(128_000); }
    if ["o1", "o3", "o4"].iter().any(|o| m.strip_prefix(o).is_some_and(|r| r.is_empty() || r.starts_with(['-', '.']))) { return Some(200_000); }
    None
}

/// The window of a model setting such as `main`, `None` when nobody knows the model.
pub fn of(cfg: &Value) -> Option<u64> {
    if let Some(n) = cfg["context_limit"].as_u64().filter(|n| *n >= SMALLEST) { return Some(n); }
    let model = cfg["model"].as_str().unwrap_or("").trim();
    if model.is_empty() { return None; }
    let provider = crate::providers::of(cfg).map(|p| p.name).unwrap_or("claude-cli");
    learned()[format!("{}:{}", provider, model.to_lowercase())].as_u64().filter(|n| *n >= SMALLEST).or_else(|| by_name(model))
}

/// The window of the main model. A `route_context_limit` the person made smaller than the window counts as the limit; its
/// stock value of 100,000 belongs to the routing alone.
pub fn of_main(cfg: &Value) -> u64 {
    let route = cfg["route_context_limit"].as_u64().filter(|n| *n > 0);
    match of(&cfg["main"]) {
        Some(n) => route.filter(|r| *r != crate::autoroute::DEFAULT_LIMIT).map(|r| r.min(n)).unwrap_or(n),
        None => route.unwrap_or(crate::autoroute::DEFAULT_LIMIT),
    }
}

pub fn main(ctx: &Ctx) -> u64 { of_main(&ctx.cfg) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_model_has_its_own_window_whatever_its_name_looks_like() {
        for (model, tokens) in [
            ("deepseek-v4.1-flash-1214", 1_000_000), ("deepseek-v4.1-flash-2599", 1_000_000), ("deepseek-v4-pro", 1_048_576),
            ("sonnet", 1_000_000), ("haiku", 1_000_000), ("opus[1m]", 1_000_000), ("claude-sonnet-5-6", 1_000_000),
            ("anthropic/claude-haiku-5.5:beta", 1_000_000), ("claude-haiku-4-5", 200_000), ("claude-sonnet-6", 1_000_000),
            ("gpt-4o", 128_000), ("deepseek-chat-v5", 1_000_000),
        ] { assert_eq!(by_name(model), Some(tokens), "{}", model); }
        assert_eq!(by_name("my-custom-local"), None);
        assert_eq!(by_name(""), None);
        assert!(table().len() > 500);
    }

    #[test]
    fn the_settings_win_and_the_stock_route_limit_does_not_shrink_a_large_model() {
        let main = |m: Value, route: u64| of_main(&json!({"main": m, "route_context_limit": route}));
        let deep = json!({"kind": "openai", "model": "deepseek-v4.1-flash-1214"});
        assert_eq!(main(deep.clone(), 100_000), 1_000_000);
        assert_eq!(main(deep, 60_000), 60_000, "a person who sets a smaller limit gets it");
        assert_eq!(main(json!({"model": "deepseek-v4.1-flash", "context_limit": 128_000}), 100_000), 128_000);
        assert_eq!(main(json!({"model": "my-custom-local"}), 100_000), 100_000);
        assert_eq!(main(json!({"model": "my-custom-local"}), 32_000), 32_000);
    }

    #[test]
    fn the_window_a_provider_reports_is_read_under_each_of_its_names() {
        for entry in [json!({"context_length": 262144}), json!({"limit": {"context": 262144}}), json!({"max_model_len": 262144}), json!({"top_provider": {"context_length": 262144}})] {
            assert_eq!(of_entry(&entry), Some(262_144), "{}", entry);
        }
        assert_eq!(of_entry(&json!({"id": "x"})), None);
    }
}
