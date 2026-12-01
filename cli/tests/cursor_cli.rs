//! The release of the cursor and the toggles of the person through the real binary: no command of the plain CLI, with
//! a terminal or without, and no forged environment value gives a model the person's rights.

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn project(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-cursor-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".penelope")).unwrap();
    d.canonicalize().unwrap()
}

fn run(dir: &PathBuf, env: &[(&str, &str)], args: &[&str]) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_penelope"));
    cmd.args(["--root", dir.join(".penelope").to_str().unwrap()]).args(args).current_dir(dir)
        .env("PENELOPE_STATE_DIR", dir.join("state")).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
}

#[test]
fn screen_grant_and_user_desktop_change_nothing_from_the_plain_cli() {
    let dir = project("grant");
    let (code, _, err) = run(&dir, &[], &["screen", "grant", "1440"]);
    assert_eq!(code, 2, "{}", err);
    assert!(err.contains("NOT released"), "{}", err);
    assert!(!dir.join("state").join("screen-grant.json").exists(), "no release was written");
    // with a pseudo terminal, as `script -qc ... /dev/null` gives it, the answer is the same
    if Command::new("script").arg("--version").output().is_ok() {
        let bin = env!("CARGO_BIN_EXE_penelope");
        let out = Command::new("script").args(["-qc", &format!("{} --root {} screen grant 1440", bin, dir.join(".penelope").display()), "/dev/null"])
            .env("PENELOPE_STATE_DIR", dir.join("state")).stdin(Stdio::null()).output().unwrap();
        assert!(!dir.join("state").join("screen-grant.json").exists(), "{}", String::from_utf8_lossy(&out.stdout));
    }
    let (code, out, _) = run(&dir, &[], &["screen", "status"]);
    assert_eq!(code, 0);
    assert!(out.contains("not released"), "{}", out);
    // the toggle of an agent
    std::fs::write(dir.join(".penelope").join("agents.json"), r#"[{"name":"a1","user_desktop":false}]"#).unwrap();
    let (code, _, err) = run(&dir, &[], &["agents", "user-desktop", "a1", "on"]);
    assert_eq!(code, 2, "{}", err);
    assert!(err.contains("NOT changed"), "{}", err);
    assert!(std::fs::read_to_string(dir.join(".penelope").join("agents.json")).unwrap().contains("\"user_desktop\":false"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_forged_actor_and_a_written_grant_file_do_not_move_the_cursor() {
    let dir = project("forged");
    std::fs::create_dir_all(dir.join("state")).unwrap();
    // the files a model with a shell could write
    std::fs::write(dir.join("state").join("screen-grant.json"), r#"{"until":99999999999,"by":"person","label":"x"}"#).unwrap();
    let person = r#"{"kind":"person","name":"","label":"Penelope","autonomous":false,"display":null}"#;
    let on_real_display = r#"{"kind":"agent","name":"x","label":"x","autonomous":true,"display":":0"}"#;
    for actor in [person, on_real_display] {
        let (code, _, err) = run(&dir, &[("PENELOPE_ACTOR", actor)], &["cursor", "10", "10", "--click"]);
        assert_eq!(code, 2, "{}", err);
        assert!(err.contains("has not released it") || err.contains("cursor is off"), "{} -> {}", actor, err);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
