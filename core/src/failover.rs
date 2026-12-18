//! Model fallback and context preflight for a turn (Ablauf 4).
//!
//! `main.fallbacks` is a list of model settings with the same shape as `main`
//! (`kind`, `base_url`, `model`, `api_key_env`, `timeout`): when the main
//! setting fails with a retriable provider error, the turn runs again on the
//! next fallback. The switch is announced with `Event::Notice`, and the
//! fallback model name goes into the euro log, so the cost stays on the model
//! that actually answered. A short cooldown file keeps a failing setting from
//! being picked again immediately. `preflight` compacts or clips before the
//! first request, so an oversized history never reaches the provider.

use serde_json::Value;

use crate::config::Ctx;

/// A provider answer that is worth one retry on another setting: 429 rate
/// limits, 502/503/529 outages and connection timeouts. Anything else (a bad
/// key, a bad address, a refused prompt) would fail there too.
pub fn retriable(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("status 429")
        || e.contains("status 502")
        || e.contains("status 503")
        || e.contains("status 529")
        || e.contains("status 504")
        || e.contains("status 524")
        || e.contains("gateway timeout")
        || (e.contains("status 500") && e.contains("overloaded"))
        || e.contains("timed out")
        || e.contains("timedout")
        || e.contains("connection")
        || e.contains("gave no answer in 3 tries")
}

/// The fallback settings of one role: `fallback` (one object) or `fallbacks`
/// (a list) next to `main`/`weak`/`scout` in `config.json`.
pub fn fallbacks_of(setting: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if setting.get("fallbacks").and_then(|v| v.as_array()).is_some() {
        for f in setting["fallbacks"].as_array().unwrap() {
            if f.is_object() {
                out.push(f.clone());
            }
        }
    } else if setting.get("fallback").and_then(|v| v.as_object()).is_some() {
        out.push(setting["fallback"].clone());
    }
    out.into_iter().filter(|f| !model_name(f).is_empty()).collect()
}

/// The model name of a setting, whatever the shape.
pub fn model_name(setting: &Value) -> String {
    setting["model"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("").to_string()
}

/// The cooldown key of a setting: kind, base URL and model. A local `qwen3:8b` that fails does not bench a hosted
/// `qwen3:8b` fallback of the same name.
pub fn key(setting: &Value) -> String {
    format!("{}|{}|{}", crate::llm::kind_of(setting),
            setting["base_url"].as_str().unwrap_or("").trim().trim_end_matches('/').to_lowercase(), model_name(setting))
}

/// The order of one turn: the picked setting, then the fallbacks that are not cooling down. A picked setting that is
/// cooling down goes last, so a failed provider is not asked first on every turn for 5 minutes; it stays in the list,
/// so a turn never runs out of settings. The caller passes `picked_cooling` false for a local primary.
pub fn candidates(picked: Value, ready_fallbacks: Vec<Value>, picked_cooling: bool) -> Vec<Value> {
    if picked_cooling && !ready_fallbacks.is_empty() {
        let mut out = ready_fallbacks;
        out.push(picked);
        out
    } else {
        let mut out = vec![picked];
        out.extend(ready_fallbacks);
        out
    }
}

fn cooldown_file(ctx: &Ctx) -> std::path::PathBuf {
    ctx.root.join("failover-cooldown.json")
}

/// A failed setting stays out for 5 minutes. The file holds
/// `{ "<key>": unix seconds }` with the key from `key`; old rows are pruned on read.
pub fn cooling_down(ctx: &Ctx, name: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(cooldown_file(ctx)) else { return false };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return false };
    let now = crate::ask::now_secs();
    v.get(name).and_then(|t| t.as_u64()).map(|t| t + 300 > now).unwrap_or(false)
}

/// Records a failed setting for 5 minutes, so the next turn skips it.
pub fn mark_cooldown(ctx: &Ctx, name: &str) {
    let path = cooldown_file(ctx);
    let mut v: Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| serde_json::json!({}));
    if !v.is_object() {
        v = serde_json::json!({});
    }
    let now = crate::ask::now_secs();
    if let Some(obj) = v.as_object_mut() {
        obj.insert(name.to_string(), serde_json::json!(now));
        obj.retain(|_, t| t.as_u64().map(|t| t + 300 > now).unwrap_or(false));
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, serde_json::to_string(&v).unwrap_or_default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retriable_names_rate_limits_outages_and_timeouts_only() {
        for e in ["x answered with status 429: slow", "x answered with status 503: down",
            "x answered with status 529: overloaded", "request timed out", "connection reset",
            "openai gave no answer in 3 tries", "x answered with status 504: Gateway Timeout"] {
            assert!(retriable(e), "{}", e);
        }
        for e in ["x answered with status 400: bad request", "x answered with status 401: bad key",
            "missing API key for openai", "the model declined this request", "stopped"] {
            assert!(!retriable(e), "{}", e);
        }
    }

    #[test]
    fn fallbacks_accept_one_object_or_a_list_and_skip_nameless_rows() {
        let list = serde_json::json!({"model": "main", "fallbacks": [{"model": "fb-1"}, {"kind": "openai"}, "x"]});
        let names: Vec<String> = fallbacks_of(&list).iter().map(model_name).collect();
        assert_eq!(names, vec!["fb-1".to_string()]);
        let one = serde_json::json!({"model": "main", "fallback": {"model": "fb-2"}});
        let names: Vec<String> = fallbacks_of(&one).iter().map(model_name).collect();
        assert_eq!(names, vec!["fb-2".to_string()]);
        assert!(fallbacks_of(&serde_json::json!({"model": "main"})).is_empty());
    }

    #[test]
    fn a_cooling_primary_is_tried_after_its_fallback() {
        let (m1, m2) = (serde_json::json!({"model": "m1"}), serde_json::json!({"model": "m2"}));
        let names = |c: Vec<Value>| c.iter().map(model_name).collect::<Vec<_>>();
        assert_eq!(names(candidates(m1.clone(), vec![m2.clone()], false)), vec!["m1", "m2"]);
        assert_eq!(names(candidates(m1.clone(), vec![m2], true)), vec!["m2", "m1"]);
        // Without a ready fallback the picked setting still runs.
        assert_eq!(names(candidates(m1, vec![], true)), vec!["m1"]);
    }

    #[test]
    fn cooldown_key_separates_local_and_cloud_same_name() {
        let local = serde_json::json!({"kind": "ollama", "base_url": "http://127.0.0.1:11434/v1", "model": "qwen3:8b"});
        let cloud = serde_json::json!({"kind": "openai", "base_url": "https://api.example.com/v1/", "model": "qwen3:8b"});
        assert_ne!(key(&local), key(&cloud));
        let dir = std::env::temp_dir().join(format!("penelope-failover-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        mark_cooldown(&ctx, &key(&local));
        assert!(cooling_down(&ctx, &key(&local)) && !cooling_down(&ctx, &key(&cloud)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cooldown_skips_a_failed_setting_for_five_minutes() {
        let dir = std::env::temp_dir().join(format!("penelope-failover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert!(!cooling_down(&ctx, "fb-1"));
        mark_cooldown(&ctx, "fb-1");
        assert!(cooling_down(&ctx, "fb-1"));
        assert!(!cooling_down(&ctx, "other"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
