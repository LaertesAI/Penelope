//! The offline forms of `penelope replay` through the real binary: sessions, show, checkpoints and the exit codes of verify.

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn project(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-replay-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".penelope/recorder")).unwrap();
    let rec = [
        r#"{"turn":1,"t":1,"user":"fix the parser","git_head":null,"dirty":false}"#,
        r#"{"step":1,"t":1,"turn":1,"tool":"read","args":{"path":"p.rs"},"ok":true,"level":1,"result_sha256":null,"bytes":13,"fail":null,"result":"fn parse() {}"}"#,
        r#"{"step":2,"t":2,"turn":1,"tool":"write","args":{"path":"p.rs"},"ok":false,"level":1,"result_sha256":null,"bytes":30,"fail":{"kind":"schema","detail":"NOT run. E_REQ text"},"result":"NOT run. E_REQ text: required"}"#,
        r#"{"step":3,"t":3,"turn":1,"tool":"write","args":{"path":"p.rs","text":"one"},"ok":true,"level":1,"result_sha256":null,"bytes":20,"fail":{"kind":"test","detail":"tests FAILED on attempt 1 of 3."},"result":"tests FAILED on attempt 1 of 3."}"#,
    ];
    std::fs::write(d.join(".penelope/recorder/demo.jsonl"), rec.join("\n") + "\n").unwrap();
    d.canonicalize().unwrap()
}

fn run(dir: &PathBuf, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_penelope"))
        .args(["--root", dir.join(".penelope").to_str().unwrap()]).args(args).current_dir(dir).env("HOME", dir)
        .stdin(Stdio::null()).output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
}

#[test]
fn sessions_show_and_checkpoints_read_the_recording_offline() {
    let d = project("read");
    let (code, out, _) = run(&d, &["replay", "sessions"]);
    assert_eq!(code, 0);
    assert!(out.contains("demo  3  2"), "{}", out);
    let (_, out, _) = run(&d, &["replay", "show", "demo", "--until", "2"]);
    assert!(out.contains("#2 write") && out.contains("FAIL schema") && !out.contains("#3 "), "{}", out);
    let cp = d.join("cp.jsonl");
    let (code, out, _) = run(&d, &["replay", "checkpoints", "--session", "demo", "--out", cp.to_str().unwrap()]);
    assert_eq!(code, 0);
    assert!(out.contains("2 checkpoints"), "{}", out);
    let text = std::fs::read_to_string(&cp).unwrap();
    assert!(text.lines().all(|l| l.contains(r#""source":"local""#)), "{}", text);
    let (_, owner, _) = run(&d, &["replay", "checkpoints", "--owner"]);
    assert!(owner.lines().all(|l| l.contains(r#""source":"owner""#)) && owner.lines().count() == 2, "{}", owner);
}

#[test]
fn verify_exits_0_1_and_3_and_the_old_form_stays() {
    let d = project("verify");
    let cp = d.join("cp.jsonl");
    run(&d, &["replay", "checkpoints", "--out", cp.to_str().unwrap()]);
    let cp = cp.to_str().unwrap().to_string();
    let verify = |index: &str, call: &str| run(&d, &["replay", "verify", "--checkpoint", &cp, "--call", call, "--index", index]);
    let good = r#"{"tool":"write","args":{"path":"p.rs","text":"two"}}"#;
    let (code, out, _) = verify("0", good);
    assert_eq!(code, 0, "{}", out);
    assert!(out.contains(r#""ok":true"#));
    assert_eq!(verify("0", r#"{"tool":"write","args":{"path":"p.rs"}}"#).0, 1);
    assert_eq!(verify("0", r#"{"tool":"nope","args":{}}"#).0, 1);
    let (code, out, _) = verify("1", good);
    assert_eq!(code, 3, "{}", out);
    assert!(out.contains("needs a test run"));
    assert_eq!(verify("5", good).0, 2);
    // the eval replay form still asks for its model
    assert_eq!(run(&d, &["replay", "run-1"]).0, 2);
}
