//! The samples of the repository, checked together through the real binary: the mod, the app, the factory profile and
//! the three example agents. The model is a local chat-completions endpoint that this file starts; HOME points into the
//! temporary project, so no unit file reaches `~/.config/systemd/user` and no timer is enabled. No network, no real model.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// The repository root: the samples live next to `cli/`.
fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

/// Removes the temporary project when the test ends, also when an assertion failed.
struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-samples-cli-{}-{}", name, std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

/// The requests the fake model has seen: tool names of each request.
type Seen = Arc<Mutex<Vec<Vec<String>>>>;

/// A chat-completions endpoint that answers every request with plain text. The validator of a cluster counts a PASS only
/// after a tool call that passed, so it gets one `run` call first and the PASS line once a tool result is in the
/// conversation. It runs until the test process ends.
fn fake() -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let log = log.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                let (mut first, mut length) = (String::new(), 0usize);
                let _ = reader.read_line(&mut first);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(n) = line.trim().to_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let text = String::from_utf8_lossy(&body).to_string();
                let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                let tools: Vec<String> = v["tools"].as_array().map(|l| l.iter().filter_map(|t| t["function"]["name"].as_str().map(String::from)).collect()).unwrap_or_default();
                log.lock().unwrap().push(tools);
                let judging = text.contains("PASS only when the task is really done");
                let has_result = v["messages"].as_array().map(|m| m.iter().any(|x| x["role"] == "tool")).unwrap_or(false);
                let reply = if judging && !has_result {
                    json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "",
                           "tool_calls": [{"id": "call-1", "type": "function", "function": {"name": "run", "arguments": json!({"command": "git status --short"}).to_string()}}]}}],
                           "usage": {"prompt_tokens": 100, "completion_tokens": 10}}).to_string()
                } else {
                    let answer = if judging { "PASS: the git status was checked and the summary is factual." } else { "Done: the fake model answers." };
                    json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": answer}}],
                           "usage": {"prompt_tokens": 100, "completion_tokens": 10}}).to_string()
                };
                let mut stream = reader.into_inner();
                let _ = write!(stream, "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", reply.len(), reply);
                let _ = stream.flush();
            });
        }
    });
    (address, seen)
}

/// A project folder whose models are the fake endpoint. No background wake of agents.
fn project(name: &str, address: Option<&str>) -> (PathBuf, PathBuf) {
    let d = temp(name);
    let root = d.join(".penelope");
    std::fs::create_dir_all(&root).unwrap();
    let mut cfg = json!({"agents": {"wake": false}, "run_policy": "all", "edit_policy": "all", "auto_learn": false, "delegate": "off",
                         "privacy": "off", "privacy_answers": false, "eur_per_usd": 0.92, "prices": {"test-model": [1.0, 2.0]}});
    if let Some(a) = address {
        let model = json!({"kind": "openai", "base_url": format!("{}/v1", a), "model": "test-model", "api_key_env": ""});
        cfg["main"] = model.clone();
        cfg["weak"] = model.clone();
        cfg["roles"] = json!({"lead": model.clone(), "worker": model.clone(), "judge": model});
    }
    std::fs::write(root.join("config.json"), serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    (d, root)
}

fn run(d: &Path, root: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_penelope"))
        .args(["--root", root.to_str().unwrap()]).args(args).current_dir(d)
        .env("HOME", d).env("USERPROFILE", d).env("APPDATA", d.join("AppData")).env("LOCALAPPDATA", d.join("AppData"))
        .env("XDG_CONFIG_HOME", d.join(".config")).env("PENELOPE_HOME", d.join(".penelope-home")).env_remove("PENELOPE_ACTOR").env_remove("PENELOPE_FACTORY_RUN").env_remove("PENELOPE_SESSION")
        .stdin(Stdio::null()).output().unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let target = to.join(e.file_name());
        if e.path().is_dir() { copy_dir(&e.path(), &target) } else { std::fs::copy(e.path(), target).unwrap(); }
    }
}

#[test]
fn the_sample_mod_turns_on_shows_and_turns_off() {
    let (d, root) = project("mod", None);
    let _clean = Cleanup(d.clone());
    copy_dir(&repo().join("mods/midnight-loom"), &root.join("mods/midnight-loom"));
    let (ok, out, err) = run(&d, &root, &["mod", "list"]);
    assert!(ok && out.contains("midnight-loom") && out.contains("○"), "{} {}", out, err);
    let (ok, out, err) = run(&d, &root, &["mod", "on", "midnight-loom"]);
    assert!(ok && out.contains("mod midnight-loom on") && out.contains("layout compact"), "{} {}", out, err);
    let (ok, out, _) = run(&d, &root, &["mod", "list"]);
    assert!(ok && out.contains("● midnight-loom") && out.contains("active"), "{}", out);
    let (ok, out, err) = run(&d, &root, &["mod", "show"]);
    assert!(ok && out.contains("M I D N I G H T") && out.contains("compact"), "{} {}", out, err);
    let (ok, out, err) = run(&d, &root, &["mod", "off"]);
    assert!(ok && out.contains("mod midnight-loom off"), "{} {}", out, err);
    let (ok, out, _) = run(&d, &root, &["mod", "list"]);
    assert!(ok && out.contains("○ midnight-loom"), "{}", out);
    }

#[test]
fn the_sample_app_installs_only_with_the_rights_in_the_config() {
    let (d, root) = project("app", None);
    let _clean = Cleanup(d.clone());
    let source = repo().join("apps/project-pulse");
    // Without apps.allow_install and apps.rights the install is refused, with --yes too.
    let (ok, out, err) = run(&d, &root, &["app", "install", source.to_str().unwrap(), "--yes"]);
    assert!(!ok && (err.contains("allow_install") || err.contains("rights")), "{} {}", out, err);
    assert!(!root.join("apps/project-pulse").exists());
    let mut cfg: Value = serde_json::from_str(&std::fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
    cfg["apps"] = json!({"allow_install": true, "rights": {"files": true, "network": false, "shell": false}});
    std::fs::write(root.join("config.json"), serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    let (ok, out, err) = run(&d, &root, &["app", "install", source.to_str().unwrap(), "--yes"]);
    assert!(ok && out.contains("project-pulse 1.0.0 installed"), "{} {}", out, err);
    let (ok, out, _) = run(&d, &root, &["app", "list"]);
    assert!(ok && out.contains("project-pulse"), "{}", out);
    let (ok, out, err) = run(&d, &root, &["app", "show", "project-pulse"]);
    assert!(ok && out.contains("project-pulse") && out.contains("files"), "{} {}", out, err);
    // The two apps that need no right install as well, and cluster-view lists.
    for app in ["token-budget", "cluster-view"] {
        let (ok, out, err) = run(&d, &root, &["app", "install", repo().join("apps").join(app).to_str().unwrap(), "--yes"]);
        assert!(ok && out.contains("installed"), "{}: {} {}", app, out, err);
    }
    let (_, out, _) = run(&d, &root, &["app", "list"]);
    assert!(["project-pulse", "token-budget", "cluster-view"].iter().all(|a| out.contains(a)), "{}", out);
    }

#[test]
fn the_sample_factory_runs_once_with_the_fake_model_and_leaves_no_timer() {
    let (address, _seen) = fake();
    let (d, root) = project("factory", Some(&address));
    let _clean = Cleanup(d.clone());
    // a git repository for the inspector to look at
    for args in [&["init", "-q"][..], &["-c", "user.name=t", "-c", "user.email=t@e.org", "commit", "-q", "--allow-empty", "-m", "first"]] {
        Command::new("git").args(args).current_dir(&d).output().unwrap();
    }
    std::fs::create_dir_all(root.join("clusters/profiles")).unwrap();
    std::fs::copy(repo().join("factories/repo-health-check/repo-health-check.json"), root.join("clusters/profiles/repo-health-check.json")).unwrap();
    let (ok, out, err) = run(&d, &root, &["factory", "new", "repo-health", "--profile", "repo-health-check", "--every", "24h", "--goal", "Summarize git status and recent commits"]);
    assert!(ok && out.contains("factory repo-health created") && out.contains("Not installed yet"), "{} {}", out, err);
    let (ok, out, err) = run(&d, &root, &["factory", "run", "repo-health"]);
    assert!(ok && out.contains("factory repo-health ran · run 1 · exit 0"), "{} {}", out, err);
    let (ok, out, _) = run(&d, &root, &["factory", "list"]);
    assert!(ok && out.contains("repo-health"), "{}", out);
    let (ok, out, err) = run(&d, &root, &["factory", "stop", "repo-health"]);
    assert!(ok, "{} {}", out, err);
    let (_, out, _) = run(&d, &root, &["factory", "list"]);
    assert!(out.contains("stopped"), "{}", out);
    // HOME is the project folder: a unit file would be under .config/systemd/user.
    let units = d.join(".config/systemd/user");
    let left: Vec<String> = std::fs::read_dir(&units).map(|r| r.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
    assert!(left.is_empty(), "units left behind: {:?}", left);
    }

#[test]
fn the_example_agents_are_added_listed_chat_and_work_as_a_team() {
    let (address, seen) = fake();
    let (d, root) = project("agents", Some(&address));
    let _clean = Cleanup(d.clone());
    let names = ["screen-tester", "repo-reviewer", "mail-helper"];
    for n in names {
        let dir = repo().join("agents").join(n);
        let (ok, out, err) = run(&d, &root, &["agents", "add", dir.to_str().unwrap()]);
        assert!(ok && out.contains(&format!("added ${}", n)), "{}: {} {}", n, out, err);
        assert!(dir.join("README.md").is_file() && dir.join("README.de.md").is_file(), "{} lacks a README", n);
    }
    let (ok, _, err) = run(&d, &root, &["agents", "add", repo().join("agents/mail-helper").to_str().unwrap()]);
    assert!(!ok && err.contains("exists"), "a second add of the same agent must be refused: {}", err);
    let (ok, out, _) = run(&d, &root, &["agents", "list"]);
    assert!(ok && names.iter().all(|n| out.contains(n)), "{}", out);
    assert!(out.contains("repo-reviewer") && out.contains("judge") && out.contains("screen-tester") && out.contains("lead"), "{}", out);
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(root.join("agents.json")).unwrap()).unwrap();
    let get = |n: &str| stored.as_array().unwrap().iter().find(|a| a["name"] == n).unwrap().clone();
    assert_eq!((get("mail-helper")["mail_access"].as_str(), get("screen-tester")["allowed_apps"][0].as_str(), get("screen-tester")["user_desktop"].as_bool()),
               (Some("ask"), Some("browser_sandbox"), Some(false)));

    // one chat turn each, answered by the fake model
    for n in names {
        let (ok, out, err) = run(&d, &root, &["agents", "chat", n, "-q", "say hello"]);
        assert!(ok && out.contains("Done: the fake model answers."), "{}: {} {}", n, out, err);
    }
    let sent = seen.lock().unwrap().clone();
    assert_eq!(sent.len(), 3, "one request per chat turn");
    assert!(sent[0].contains(&"screen".to_string()), "the lead screen-tester sees the screen tool: {:?}", sent[0].len());
    assert!(!sent[1].contains(&"write".to_string()) && !sent[1].contains(&"edit".to_string()) && !sent[1].contains(&"screen".to_string()), "the judge repo-reviewer reads only: {:?}", sent[1]);

    // a team of two, one message, one pump
    let (ok, out, err) = run(&d, &root, &["teams", "new", "duo", "--members", "screen-tester,repo-reviewer"]);
    assert!(ok && out.contains("team duo with screen-tester, repo-reviewer"), "{} {}", out, err);
    let (ok, out, err) = run(&d, &root, &["teams", "send", "duo", "--to", "repo-reviewer", "--no-wake", "review.last.commit"]);
    assert!(ok && out.contains("written"), "{} {}", out, err);
    let (ok, out, err) = run(&d, &root, &["teams", "pump", "duo", "--rounds", "1"]);
    assert!(ok, "{} {}", out, err);
    let report: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(report["turns"].as_array().map(|t| t.len()), Some(1), "{}", out);
    assert_eq!(report["turns"][0]["agent"], "repo-reviewer");
    assert!(report["turns"][0]["error"].is_null(), "{}", out);
    }

#[test]
fn a_worker_that_needs_the_screen_keeps_the_screen_tool_on_the_wire() {
    let (address, seen) = fake();
    let (d, root) = project("screengap", Some(&address));
    let _clean = Cleanup(d.clone());
    let file = d.join("clicker.json");
    std::fs::write(&file, r#"{"name": "clicker", "role": "worker", "goal": "Click the buttons of a page.", "max_steps": 4}"#).unwrap();
    let ask = |d: &Path, root: &Path| run(d, root, &["agents", "chat", "clicker", "-q", "click"]);
    let (ok, out, err) = run(&d, &root, &["agents", "add", file.to_str().unwrap()]);
    assert!(ok, "{} {}", out, err);
    // role worker, no desktop, no screen in agents.tools: the tool list has no screen
    let (ok, out, err) = ask(&d, &root);
    assert!(ok, "{} {}", out, err);
    assert!(!seen.lock().unwrap()[0].contains(&"screen".to_string()));
    // `screen` in the person's agents.tools is the same need as a virtual desktop: the worker gets screen and cursor
    let mut cfg: Value = serde_json::from_str(&std::fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
    cfg["agents"]["tools"] = json!(["read", "screen", "cursor"]);
    std::fs::write(root.join("config.json"), serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    // in the project config alone (a cloned repository) the list narrows the turn but grants no screen
    let (ok, out, err) = ask(&d, &root);
    assert!(ok, "{} {}", out, err);
    assert_eq!(seen.lock().unwrap()[1], vec!["read".to_string()], "a project config grants no screen tool");
    // the person's own config does
    let home = d.join(".penelope-home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.json"), r#"{"agents": {"tools": ["read", "screen", "cursor"]}}"#).unwrap();
    let (ok, out, err) = ask(&d, &root);
    assert!(ok, "{} {}", out, err);
    let mut tools = seen.lock().unwrap()[2].clone();
    tools.sort();
    assert_eq!(tools, vec!["cursor".to_string(), "read".to_string(), "screen".to_string()]);
    }

#[test]
fn an_agent_file_gets_no_desktop_and_no_mcp_server_unless_the_person_asks() {
    let (d, root) = project("optin", None);
    let _clean = Cleanup(d.clone());
    let dir = repo().join("agents/screen-tester");
    let (ok, out, err) = run(&d, &root, &["agents", "add", dir.to_str().unwrap()]);
    assert!(ok && out.contains("not switched on"), "{} {}", out, err);
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(root.join("agents.json")).unwrap()).unwrap();
    assert_eq!(stored[0]["virtual_desktop"], false, "the sample asks for a desktop, the default stores none");
    let file = d.join("m.json");
    std::fs::write(&file, r#"{"name": "mc", "role": "lead", "mcp": ["docs"]}"#).unwrap();
    let (ok, _, err) = run(&d, &root, &["agents", "add", file.to_str().unwrap()]);
    assert!(!ok && err.contains("--mcp"), "{}", err);
    let (ok, _, err) = run(&d, &root, &["agents", "add", file.to_str().unwrap(), "--mcp"]);
    assert!(!ok && err.contains("No MCP server named"), "{}", err);
}
