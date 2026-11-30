//! The modes of Penelope: one name that sets the policies a turn works under.
//!
//! A mode is a preset, not a hidden switch: `penelope mode auto` writes the same fields into `config.json` that the
//! setup writes. The mode is shown in the side panel. `safe` refuses every file change and every command outside the
//! read-only list; `power` runs and changes without a question, and is meant for a folder you can throw away.

use crate::config::Ctx;
use serde_json::json;

pub const MODES: &[(&str, &str)] = &[
    ("auto", "searches go to the scout, safe commands run, a file change asks"),
    ("manual", "the lead does every step itself; no scout"),
    ("safe", "read-only: no file change, no command outside the read-only list"),
    ("review", "like auto, and an agent always adds the judge step"),
    ("plan", "read-only like safe, and the model ends with a plan to approve; /plan approve lets it act"),
    ("privacy", "the fixed rules and the PII level on every text, no scout, no auto-learning"),
    ("power", "every command and every change runs without a question; use a throw-away folder"),
];

pub fn names() -> Vec<&'static str> {
    MODES.iter().map(|(n, _)| *n).collect()
}

pub fn current(ctx: &Ctx) -> String {
    let name = ctx.cfg["mode"].as_str().unwrap_or("auto").to_string();
    if names().contains(&name.as_str()) { name } else { "auto".to_string() }
}

/// The fields one mode sets, as (delegate, run_policy, edit_policy, auto_learn, privacy, agent_verify).
fn fields(name: &str) -> (&'static str, &'static str, &'static str, bool, &'static str, bool) {
    match name {
        "manual" => ("off", "safe", "ask", true, "rules", true),
        "safe" | "plan" => ("off", "safe", "never", false, "rules", true),
        "review" => ("auto", "safe", "ask", true, "rules", true),
        "privacy" => ("off", "safe", "ask", false, "pii", true),
        "power" => ("auto", "all", "all", true, "rules", false),
        _ => ("auto", "safe", "ask", true, "rules", true),
    }
}

/// Writes the fields of one mode into the settings in memory, without saving. The name must be one of `MODES`.
/// `api::save_settings` and `apply` both use it, so a mode set from the desktop sets the same policies.
pub fn preset(cfg: &mut serde_json::Value, name: &str) -> Result<String, String> {
    let name = name.trim().to_lowercase();
    if !names().contains(&name.as_str()) {
        return Err(format!("NOT set. {} is no mode. The modes are: {}.", name, names().join(", ")));
    }
    let (delegate, run, edit, learn, privacy, verify) = fields(&name);
    cfg["mode"] = json!(name);
    cfg["delegate"] = json!(delegate);
    cfg["run_policy"] = json!(run);
    cfg["edit_policy"] = json!(edit);
    cfg["auto_learn"] = json!(learn);
    cfg["privacy"] = json!(privacy);
    cfg["privacy_answers"] = json!(privacy != "off");
    cfg["agent_verify"] = json!(verify);
    Ok(name)
}

/// The settings of one mode. `mode` itself is stored as well, so `penelope mode` can show it after a restart.
pub fn apply(ctx: &mut Ctx, name: &str) -> Result<String, String> {
    let name = preset(&mut ctx.cfg, name)?;
    let (delegate, run, edit, _, _, _) = fields(&name);
    // Only the fields of the mode: the rest of the file stays as another process or the person left it.
    if let Err(e) = crate::config::save_keys(ctx, &["mode", "delegate", "run_policy", "edit_policy", "auto_learn", "privacy", "privacy_answers", "agent_verify"]) {
        return Err(if e.starts_with("NOT saved") { e } else { format!("NOT saved. {}", e) });
    }
    Ok(format!("mode {}: {}. delegate {}, commands {}, file changes {}{}.", name, MODES.iter().find(|(n, _)| *n == name).map(|(_, d)| *d).unwrap_or(""),
               delegate, run, if edit == "never" { "refused" } else { edit },
               if name == "review" { ", the judge is always added" } else { "" }))
}

pub fn report(ctx: &Ctx) -> String {
    let now = current(ctx);
    let mut out = format!("mode: {}\n\n", now);
    for (name, what) in MODES {
        out.push_str(&format!("{} {:<8} {}\n", if *name == now { "●" } else { "○" }, name, what));
    }
    out.push_str("\npenelope mode NAME sets one; /mode NAME does the same in the interface.\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mode_sets_the_policies_and_safe_refuses_changes() {
        let dir = std::env::temp_dir().join(format!("penelope-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        assert!(apply(&mut ctx, "safe").unwrap().contains("file changes refused"));
        assert_eq!((ctx.cfg["edit_policy"].as_str(), ctx.cfg["run_policy"].as_str(), ctx.cfg["delegate"].as_str()), (Some("never"), Some("safe"), Some("off")));
        assert_eq!(current(&ctx), "safe");
        assert!(apply(&mut ctx, "power").unwrap().contains("commands all"));
        assert_eq!((ctx.cfg["edit_policy"].as_str(), ctx.cfg["run_policy"].as_str()), (Some("all"), Some("all")));
        assert!(apply(&mut ctx, "nope").unwrap_err().contains("no mode"));
        assert!(report(&ctx).contains("● power"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_mode_refuses_changes_and_tells_the_model_to_end_with_a_plan() {
        let dir = std::env::temp_dir().join(format!("penelope-mode-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        assert!(!crate::backend::rules(&ctx).contains("PLAN MODE"));
        assert!(apply(&mut ctx, "plan").unwrap().contains("file changes refused"));
        assert_eq!(current(&ctx), "plan");
        let rules = crate::backend::rules(&ctx);
        assert!(rules.contains("PLAN MODE is on") && rules.contains("numbered plan"), "{}", rules);
        let (said, ok) = crate::tools::dispatch_retry_plain(&ctx, "lead", "write", &serde_json::json!({"path": "a.txt", "text": "x", "cwd": dir.to_string_lossy()}));
        assert!(said.starts_with("NOT changed") && said.contains("file changes are refused") && !dir.join("a.txt").exists(), "{} {}", ok, said);
        let (_, ok) = crate::tools::dispatch_retry_plain(&ctx, "lead", "tree", &serde_json::json!({"cwd": dir.to_string_lossy()}));
        assert!(ok, "reading stays possible");
        assert!(apply(&mut ctx, "auto").is_ok());
        assert!(!crate::backend::rules(&ctx).contains("PLAN MODE"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
