//! `penelope mod components` and `penelope mod show`: the registry of components and the ui block of the active mod.

use std::path::PathBuf;
use std::process::Command;

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-mod-ui-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run_in(dir: &PathBuf, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_penelope")).current_dir(dir).args(args).output().unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
}

#[test]
fn components_lists_both_surfaces_and_help_names_the_commands() {
    let dir = temp("components");
    let (ok, out, err) = run_in(&dir, &["mod", "components"]);
    assert!(ok, "{} {}", out, err);
    for id in ["tabs", "home.logo", "panel.subagents", "panel.tokens", "composer", "rail.chat", "side.tokens"] {
        assert!(out.contains(id), "{} is missing: {}", id, out);
    }
    assert!(out.contains("cli") && out.contains("desktop") && out.contains("both"), "{}", out);
    let (_, help, _) = run_in(&dir, &["--help"]);
    assert!(help.contains("penelope mod components") && help.contains("penelope mod show"), "{}", help);
}

#[test]
fn show_prints_the_ui_block_of_the_active_mod() {
    let dir = temp("show");
    let (_, none, _) = run_in(&dir, &["mod", "show"]);
    assert!(none.contains("no mod is active"), "{}", none);
    let mod_dir = dir.join(".penelope/mods/calm");
    std::fs::create_dir_all(&mod_dir).unwrap();
    std::fs::write(mod_dir.join(".penelope-mod.json"),
                   r##"{"name": "calm", "ui": {"hide": ["tabs"], "labels": {"home.logo": "Ithaka"}, "tokens": {"accent": "#336699"}}}"##).unwrap();
    std::fs::write(dir.join(".penelope/mods.json"), r#"{"active": "calm", "version": 1}"#).unwrap();
    let (ok, out, err) = run_in(&dir, &["mod", "show"]);
    assert!(ok, "{} {}", out, err);
    assert!(out.contains("\"tabs\"") && out.contains("Ithaka") && out.contains("#336699"), "{}", out);
    let (_, list, _) = run_in(&dir, &["mod", "list"]);
    assert!(list.contains("ui: 1 hidden"), "{}", list);
    std::fs::write(mod_dir.join(".penelope-mod.json"), r#"{"name": "calm", "ui": {"hide": ["nope"]}}"#).unwrap();
    let (_, broken, _) = run_in(&dir, &["mod", "list"]);
    assert!(broken.contains("refused") && broken.contains("home.logo"), "{}", broken);
}
