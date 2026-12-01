//! Billing source of an agent, a factory or an app. Only the person sets it: no model tool and no `agent_create`
//! call reaches `set`. The default is `plan`. Nothing here calls a network; plan and payg show their state from config.

use crate::config::Ctx;
use serde_json::{json, Value};

/// plan: the monthly quota of the coding plan. payg: pay as you go with a monthly limit in EUR. own_key: the person's
/// own provider key. cli_subscription: the official CLI backend, allowed but flagged. local: a local model, free.
pub const SOURCES: [&str; 5] = ["plan", "payg", "own_key", "cli_subscription", "local"];
pub const SCOPES: [&str; 3] = ["agents", "factories", "apps"];

fn path(ctx: &Ctx) -> std::path::PathBuf { ctx.root.join("billing.json") }

fn load(ctx: &Ctx) -> Value {
    std::fs::read_to_string(path(ctx)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}))
}

/// Reads the stored value of a factory or an app: `{source, monthly_limit_eur}`. The default is plan.
pub fn get(ctx: &Ctx, scope: &str, name: &str) -> Value {
    normalize(&load(ctx)[scope][name])
}

/// A stored or unknown value as `{source, monthly_limit_eur}`. An unknown source falls back to plan.
pub fn normalize(v: &Value) -> Value {
    let src = v["source"].as_str().filter(|s| SOURCES.contains(s)).unwrap_or("plan");
    let limit = if src == "payg" { v["monthly_limit_eur"].as_f64().filter(|l| *l >= 0.0).map(|l| json!(l)).unwrap_or(Value::Null) } else { Value::Null };
    json!({"source": src, "monthly_limit_eur": limit})
}

/// The checked value to store. payg takes a limit of 0 to 10000 EUR, the others take none.
pub fn checked(source: &str, monthly_limit_eur: Option<f64>) -> Result<Value, String> {
    let source = source.trim().to_lowercase();
    if !SOURCES.contains(&source.as_str()) {
        return Err(format!("billing must be one of {}.", SOURCES.join(", ")));
    }
    if let Some(l) = monthly_limit_eur {
        if source != "payg" { return Err("A monthly limit belongs to payg only.".to_string()); }
        if !(0.0..=10000.0).contains(&l) { return Err("The monthly limit is 0 to 10000 EUR.".to_string()); }
    }
    Ok(json!({"source": source, "monthly_limit_eur": monthly_limit_eur}))
}

/// The person's choice for a factory or an app. Agents go through `agents::set_billing`.
pub fn set(ctx: &Ctx, scope: &str, name: &str, source: &str, monthly_limit_eur: Option<f64>) -> Result<Value, String> {
    if !["factories", "apps"].contains(&scope) { return Err("scope is factories or apps here.".to_string()); }
    let v = checked(source, monthly_limit_eur)?;
    let known = match scope {
        "factories" => crate::factories::load(ctx).unwrap_or_default().iter().any(|f| f.name == name),
        _ => crate::apps::installed(ctx).iter().any(|a| a.folder == name),
    };
    if !known { return Err(format!("no {} named '{}'.", if scope == "factories" { "factory" } else { "installed app" }, name)); }
    store(ctx, scope, name, v)
}

fn store(ctx: &Ctx, scope: &str, name: &str, v: Value) -> Result<Value, String> {
    let _lock = crate::fslock::Lock::take(&ctx.root, "billing.lock")?;
    let mut all = load(ctx);
    if !all.is_object() { all = json!({}); }
    all[scope][name] = v.clone();
    let _ = std::fs::create_dir_all(&ctx.root);
    std::fs::write(path(ctx), serde_json::to_string_pretty(&all).unwrap()).map_err(|e| format!("cannot write billing.json: {}", e))?;
    Ok(v)
}

/// The hint flags of a source. `recommend`: always-on work on the plan quota eats the 5-hour window of the person's own
/// coding. `warn`: consumer subscriptions are meant for personal interactive use.
pub fn flags(source: &str, always_on: bool) -> Value {
    json!({"recommend": if source == "plan" && always_on { "use payg or a separate budget" } else { "" },
           "warn": if source == "cli_subscription" { "consumer subscriptions are meant for personal interactive use; providers may limit or block continuous automated use" } else { "" }})
}

/// `{source, monthly_limit_eur, recommend, warn}` for a factory or an app.
pub fn row(ctx: &Ctx, scope: &str, name: &str, always_on: bool) -> Value {
    let mut v = get(ctx, scope, name);
    let f = flags(v["source"].as_str().unwrap_or("plan"), always_on);
    v["recommend"] = f["recommend"].clone();
    v["warn"] = f["warn"].clone();
    v["always_on"] = json!(always_on);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-billing-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        Ctx { root, cfg: json!({}) }
    }

    #[test]
    fn the_default_is_plan_and_a_set_value_is_kept_per_scope_and_name() {
        let c = ctx("a");
        assert_eq!(get(&c, "factories", "nightly")["source"], "plan");
        store(&c, "factories", "nightly", checked("payg", Some(20.0)).unwrap()).unwrap();
        store(&c, "apps", "nightly", checked("local", None).unwrap()).unwrap();
        assert_eq!(get(&c, "factories", "nightly"), json!({"source": "payg", "monthly_limit_eur": 20.0}));
        assert_eq!(get(&c, "apps", "nightly")["source"], "local");
    }

    #[test]
    fn only_an_installed_app_or_a_stored_factory_takes_a_billing_entry() {
        let c = ctx("e");
        assert!(set(&c, "factories", "ghost", "local", None).unwrap_err().contains("no factory named 'ghost'"));
        assert!(set(&c, "apps", "ghost", "local", None).unwrap_err().contains("no installed app named 'ghost'"));
        let dir = crate::apps::apps_dir(&c).join("real");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::apps::MANIFEST), json!({"name": "real", "version": "1.0.0", "entry": "index.html"}).to_string()).unwrap();
        std::fs::write(dir.join("index.html"), "<p>x</p>").unwrap();
        assert_eq!(set(&c, "apps", "real", "payg", Some(5.0)).unwrap()["source"], "payg");
        assert_eq!(get(&c, "apps", "real")["monthly_limit_eur"], 5.0);
        assert!(!std::fs::read_to_string(path(&c)).unwrap().contains("ghost"), "no orphan entry");
    }

    #[test]
    fn a_bad_source_a_limit_on_the_wrong_source_and_a_wrong_scope_are_refused() {
        let c = ctx("b");
        assert!(checked("credit_card", None).is_err());
        assert!(checked("plan", Some(5.0)).is_err());
        assert!(checked("payg", Some(-1.0)).is_err());
        assert!(set(&c, "agents", "x", "plan", None).is_err());
    }

    #[test]
    fn always_on_work_on_the_plan_is_recommended_payg_and_a_cli_subscription_is_warned() {
        let c = ctx("c");
        assert_eq!(row(&c, "apps", "a", true)["recommend"], "use payg or a separate budget");
        assert_eq!(row(&c, "apps", "a", true)["always_on"], true);
        assert_eq!(row(&c, "apps", "a", false)["recommend"], "");
        store(&c, "apps", "a", checked("cli_subscription", None).unwrap()).unwrap();
        let r = row(&c, "apps", "a", true);
        assert_eq!(r["recommend"], "");
        assert!(r["warn"].as_str().unwrap().contains("personal interactive use"));
    }
}
