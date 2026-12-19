//! `penelope memory import-obsidian VAULT --json` prints the report as one JSON line the desktop parses.

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-import-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

#[test]
fn import_obsidian_json_is_one_line_with_the_report() {
    let base = temp("json");
    let home = base.join("home");
    let vault = base.join("Vault");
    let shared = base.join("shared");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(vault.join("One.md"), "# One\nSee [[Two]].\n").unwrap();
    std::fs::write(vault.join("Two.md"), "# Two\n").unwrap();
    std::fs::write(home.join("config.json"), serde_json::json!({"shared_memory": {"dir": shared.to_str().unwrap()}}).to_string()).unwrap();
    let run = |extra: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_penelope"))
            .args(["--root", home.to_str().unwrap(), "memory", "import-obsidian", vault.to_str().unwrap()]).args(extra)
            .current_dir(&base).env("PENELOPE_HOME", &home).env("PENELOPE_STATE_DIR", base.join("state"))
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).output().unwrap();
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    let (code, out, err) = run(&["--dry-run", "--json"]);
    assert_eq!(code, 0, "{}", err);
    assert_eq!(out.trim().lines().count(), 1, "one line: {}", out);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!((v["new"].as_u64(), v["dry_run"].as_bool()), (Some(2), Some(true)), "{}", v);
    for key in ["changed", "unchanged", "skipped", "attachments", "target", "indexed"] {
        assert!(!v[key].is_null(), "{} in {}", key, v);
    }
    assert!(!shared.join("obsidian").exists(), "a dry run writes nothing");
    let (code, out, _) = run(&["--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!((v["new"].as_u64(), v["dry_run"].as_bool(), v["indexed"]["new"].as_u64()), (Some(2), Some(false), Some(2)), "{}", v);
    // without the flag the plain summary stays
    let (_, out, _) = run(&[]);
    assert!(out.contains("unchanged") && serde_json::from_str::<serde_json::Value>(out.trim()).is_err(), "{}", out);
}
