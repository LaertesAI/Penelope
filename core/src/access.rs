//! The access level: one of three names for the two policies a person sets most often, `run_policy` and
//! `edit_policy`. The desktop shows it in the composer, the terminal interface with `/access`, the command line with
//! `penelope access`. Every other gate stays as it is: the permissions per tool group, the rights of a work mode, the
//! safe list of a scout and the question gate.
//!
//! - `full`: every command and every file change runs without a question (`all`, `all`).
//! - `dangerous`: file changes and the commands of the safe list run; any other command asks (`safe`, `all`).
//! - `every`: every command and every file change of the lead asks (`ask`, `ask`). A scout still runs its read-only
//!   commands, because a question per `ls` would stop it.
//!
//! A config written before the levels existed (`safe`, `ask`) shows as `dangerous`: its commands behave the same, and
//! its file changes ask, which is stricter.

use crate::config::Ctx;
use serde_json::{json, Value};

/// (name, run_policy, edit_policy, English line, German label, German line)
pub const LEVELS: [(&str, &str, &str, &str, &str, &str); 3] = [
    ("full", "all", "all", "every command and every file change runs without a question",
     "Voller Zugriff", "Befehle und Dateiänderungen laufen ohne Rückfrage."),
    ("dangerous", "safe", "all", "file changes and safe commands run; any other command asks",
     "Bei gefährlichen Befehlen fragen", "Dateiänderungen und sichere Befehle laufen. Alles andere fragt dich."),
    ("every", "ask", "ask", "every command and every file change asks",
     "Bei jedem Befehl fragen", "Jeder Befehl und jede Dateiänderung wartet auf dein Ja."),
];

pub fn names() -> Vec<&'static str> {
    LEVELS.iter().map(|l| l.0).collect()
}

/// The level the two policies of these settings amount to. The run policy decides; see the module text.
pub fn current(cfg: &Value) -> &'static str {
    match cfg["run_policy"].as_str().unwrap_or("safe") {
        "all" => "full",
        "ask" => "every",
        _ => "dangerous",
    }
}

/// Writes the two policies of one level into the settings in memory, without saving.
pub fn preset(cfg: &mut Value, name: &str) -> Result<&'static str, String> {
    let wanted = name.trim().to_lowercase();
    let level = LEVELS.iter().find(|l| l.0 == wanted || l.4.eq_ignore_ascii_case(&wanted))
        .ok_or_else(|| format!("NOT set. {} is no access level. The levels are: {}.", name.trim(), names().join(", ")))?;
    cfg["run_policy"] = json!(level.1);
    cfg["edit_policy"] = json!(level.2);
    Ok(level.0)
}

/// Sets a level and saves only its two keys.
pub fn apply(ctx: &mut Ctx, name: &str) -> Result<String, String> {
    let mut cfg = ctx.cfg.clone();
    let level = preset(&mut cfg, name)?;
    let copy = Ctx { root: ctx.root.clone(), cfg: cfg.clone() };
    crate::config::save_keys(&copy, &["run_policy", "edit_policy"])
        .map_err(|e| if e.starts_with("NOT saved") { e } else { format!("NOT saved. {}", e) })?;
    ctx.cfg = cfg;
    Ok(format!("access {}: {}.", level, line(level)))
}

fn line(name: &str) -> &'static str {
    LEVELS.iter().find(|l| l.0 == name).map(|l| l.3).unwrap_or("")
}

/// The three levels with the current one marked, for the desktop menu and `penelope access --json`.
pub fn rows(cfg: &Value) -> Value {
    let now = current(cfg);
    json!({
        "current": now,
        "levels": LEVELS.iter().map(|l| json!({"name": l.0, "run_policy": l.1, "edit_policy": l.2, "line": l.3,
                                               "label": l.4, "text": l.5, "current": l.0 == now})).collect::<Vec<_>>(),
    })
}

/// The text of `penelope access` and `/access` without a level.
pub fn report(cfg: &Value) -> String {
    let now = current(cfg);
    let mut out = format!("access: {} (commands {}, file changes {})\n\n", now,
                          cfg["run_policy"].as_str().unwrap_or("safe"), cfg["edit_policy"].as_str().unwrap_or("ask"));
    for l in LEVELS {
        out.push_str(&format!("{} {:<10} {}\n", if l.0 == now { "●" } else { "○" }, l.0, l.3));
    }
    out.push_str("\npenelope access LEVEL sets one; /access LEVEL does the same in the interface.\n");
    out
}

/// `penelope access [LEVEL] [--json]`.
pub fn cli(ctx: &mut Ctx, args: &[String]) -> Result<String, String> {
    let json_out = args.iter().any(|a| a == "--json");
    let level = args.iter().find(|a| !a.starts_with("--"));
    if let Some(name) = level {
        let text = apply(ctx, name)?;
        return Ok(if json_out { rows(&ctx.cfg).to_string() } else { text });
    }
    Ok(if json_out { rows(&ctx.cfg).to_string() } else { report(&ctx.cfg) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_level_sets_both_policies_and_reads_back() {
        for (name, run, edit) in [("full", "all", "all"), ("dangerous", "safe", "all"), ("every", "ask", "ask")] {
            let mut cfg = json!({"run_policy": "safe", "edit_policy": "ask"});
            assert_eq!(preset(&mut cfg, name).unwrap(), name);
            assert_eq!((cfg["run_policy"].as_str(), cfg["edit_policy"].as_str()), (Some(run), Some(edit)), "{}", name);
            assert_eq!(current(&cfg), name);
        }
        let mut cfg = json!({});
        assert_eq!(preset(&mut cfg, "Voller Zugriff").unwrap(), "full", "the German label works too");
        assert!(preset(&mut cfg, "yolo").unwrap_err().starts_with("NOT set."));
    }

    #[test]
    fn an_old_config_shows_as_dangerous_and_the_rows_mark_it() {
        let cfg = json!({"run_policy": "safe", "edit_policy": "ask"});
        assert_eq!(current(&cfg), "dangerous");
        assert_eq!(current(&json!({})), "dangerous", "the defaults");
        let rows = rows(&cfg);
        assert_eq!(rows["current"], "dangerous");
        let marked: Vec<&str> = rows["levels"].as_array().unwrap().iter().filter(|l| l["current"] == true).map(|l| l["name"].as_str().unwrap()).collect();
        assert_eq!(marked, ["dangerous"]);
        assert!(report(&cfg).contains("● dangerous"));
    }

    #[test]
    fn apply_saves_only_the_two_policies() {
        let dir = std::env::temp_dir().join(format!("penelope-access-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["route"] = json!("auto");          // in memory only: must not reach the file
        let text = apply(&mut ctx, "every").unwrap();
        assert!(text.starts_with("access every"), "{}", text);
        let disk: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(".penelope/config.json")).unwrap()).unwrap();
        assert_eq!((disk["run_policy"].as_str(), disk["edit_policy"].as_str()), (Some("ask"), Some("ask")));
        assert_ne!(disk["route"], json!("auto"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
