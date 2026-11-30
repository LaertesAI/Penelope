//! Installing a plugin from a chat through the real binary: a fake model calls `plugin_install`, a thread plays the
//! person and answers the dialog through the question files, and the registry shows what landed. A local marketplace
//! and a local git repository stand in for Claude Code's marketplaces and GitHub.

use penelope_core::llm::fake;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args).status().unwrap().success();
    assert!(ok, "git {:?}", args);
}

/// A plugin with one skill, one slash command and one MCP server.
fn plugin(parent: &Path, name: &str) -> PathBuf {
    let dir = parent.join(name);
    std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(dir.join("skills/hello")).unwrap();
    std::fs::create_dir_all(dir.join("commands")).unwrap();
    std::fs::write(dir.join(".claude-plugin/plugin.json"), json!({"name": name, "description": "demo"}).to_string()).unwrap();
    std::fs::write(dir.join("skills/hello/SKILL.md"), "---\nname: hello\ndescription: Say hello in a friendly way\n---\nSay hello.").unwrap();
    std::fs::write(dir.join("commands/greet.md"), "---\ndescription: Greet someone\nargument-hint: NAME\n---\nGreet $ARGUMENTS warmly.").unwrap();
    std::fs::write(dir.join(".mcp.json"), r#"{"mcpServers": {"echo": {"command": "python3", "args": ["${CLAUDE_PLUGIN_ROOT}/server.py"]}}}"#).unwrap();
    std::fs::write(dir.join("server.py"), "print('x')\n").unwrap();
    dir
}

struct World {
    dir: PathBuf,
    address: String,
    seen: Arc<Mutex<Vec<fake::Seen>>>,
}

fn world(tag: &str, replies: Vec<(u16, String)>, extra: Value) -> World {
    let dir = std::env::temp_dir().join(format!("penelope-plugin-chat-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".penelope")).unwrap();
    let (address, seen) = fake::serve(replies);
    let model = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "gpt-x", "api_key_env": "PENELOPE_PLUGIN_CHAT_KEY"});
    let mut config = json!({"main": model, "weak": model, "route": "fixed", "prices": {"gpt-x": [3.0, 15.0]}, "eur_per_usd": 1.0,
                            "plugin_home": dir.join("home").to_string_lossy(), "plugin_dirs": [], "claude_json": dir.join("none.json").to_string_lossy()});
    for (k, v) in extra.as_object().unwrap() { config[k] = v.clone(); }
    std::fs::write(dir.join(".penelope/config.json"), config.to_string()).unwrap();
    World { dir: dir.canonicalize().unwrap(), address, seen }
}

fn tool_call(name: &str, args: Value) -> (u16, String) {
    (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null, "tool_calls": [
        {"id": "call_1", "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 10}}).to_string())
}

fn text(text: &str) -> (u16, String) {
    (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": text}}], "usage": {"prompt_tokens": 120, "completion_tokens": 5}}).to_string())
}

/// Runs `penelope ask`. With `answer`, a thread answers every question dialog with that label and returns the questions.
fn ask(w: &World, prompt: &str, answer: Option<&'static str>) -> (i32, String, Vec<String>) {
    let ask_dir = w.dir.join("ask");
    let _ = std::fs::remove_dir_all(&ask_dir);
    std::fs::create_dir_all(&ask_dir).unwrap();
    let questions = Arc::new(Mutex::new(Vec::<String>::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let person = answer.map(|label| {
        let (dir, questions, stop) = (ask_dir.clone(), questions.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                for e in std::fs::read_dir(&dir).unwrap().flatten() {
                    let path = e.path();
                    if path.extension().map(|x| x == "req").unwrap_or(false) {
                        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_default()).unwrap_or_default();
                        if v["questions"].is_null() { continue; }
                        questions.lock().unwrap().push(v["questions"][0]["question"].as_str().unwrap_or("").to_string());
                        let reply = json!({"answers": [{"labels": [label], "text": null, "closed": false}]}).to_string();
                        let _ = std::fs::write(path.with_extension("ans"), reply);
                        let _ = std::fs::remove_file(&path);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        })
    });
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_penelope"));
    cmd.args(["--root", w.dir.join(".penelope").to_str().unwrap(), "ask", "--json", prompt])
        .env("PENELOPE_PLUGIN_CHAT_KEY", "test-key-plugin-chat-0123456789").env("HOME", &w.dir).env("PENELOPE_HOME", w.dir.join("phome"))
        .env_remove("ANTHROPIC_API_KEY").env_remove("PENELOPE_ASK_DIR").env_remove("PENELOPE_APPROVE_DIR")
        .current_dir(&w.dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if answer.is_some() { cmd.env("PENELOPE_ASK_DIR", &ask_dir); }
    let out = cmd.output().unwrap();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    if let Some(h) = person { let _ = h.join(); }
    let asked = questions.lock().unwrap().clone();
    (out.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)), asked)
}

fn penelope(w: &World, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_penelope"))
        .args(["--root", w.dir.join(".penelope").to_str().unwrap()]).args(args)
        .env("HOME", &w.dir).env("PENELOPE_HOME", w.dir.join("phome")).env_remove("ANTHROPIC_API_KEY")
        .current_dir(&w.dir).output().unwrap();
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

fn registry(w: &World) -> Value {
    serde_json::from_str(&std::fs::read_to_string(w.dir.join(".penelope/plugins.json")).unwrap_or_else(|_| "{\"plugins\": []}".to_string())).unwrap()
}

fn tool_message(w: &World, request: usize) -> String {
    let seen = w.seen.lock().unwrap();
    seen[request].body["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").map(|m| m["content"].as_str().unwrap_or("").to_string()).unwrap_or_default()
}

#[test]
fn a_plugin_named_in_the_chat_installs_from_the_marketplace_after_the_yes_and_its_command_runs() {
    let probe = tempdir_for_market("market-yes");
    plugin(&probe.join("market/plugins"), "greeter");
    std::fs::create_dir_all(probe.join("market/.claude-plugin")).unwrap();
    std::fs::write(probe.join("market/.claude-plugin/marketplace.json"),
                   json!({"name": "demo-market", "plugins": [{"name": "greeter", "source": "./plugins/greeter", "description": "greets"}]}).to_string()).unwrap();
    let w = world("yes", vec![tool_call("plugin_install", json!({"target": "greeter", "reason": "the user asked for a greeting tool"})),
                              text("greeter is installed"), text("Greet Ada warmly done")],
                  json!({"marketplace_dirs": [probe.join("market").to_string_lossy()]}));
    let (code, out, asked) = ask(&w, "install the greeter plugin", Some("Install, tools denied"));
    assert_eq!(code, 0, "{}", out);
    assert_eq!(asked.len(), 1, "one dialog, one yes: {:?}", asked);
    assert!(asked[0].contains("plugin greeter") && asked[0].contains("marketplace demo-market") && asked[0].contains("MCP server greeter-echo runs python3")
            && asked[0].contains("1 skills, 1 commands") && asked[0].contains("the user asked for a greeting tool"), "{}", asked[0]);
    let said = tool_message(&w, 1);
    assert!(said.contains("plugin greeter registered") && said.contains("tools denied"), "{}", said);
    let reg = registry(&w);
    let entry = &reg["plugins"][0];
    assert_eq!((entry["name"].as_str(), entry["allow"].as_bool()), (Some("greeter"), Some(false)), "{}", reg);
    assert!(entry["dir"].as_str().unwrap().starts_with(w.dir.join("home").to_str().unwrap()), "the plugin lives in Penelope's plugin home: {}", entry["dir"]);
    assert!(entry["mcpServers"]["greeter-echo"]["args"][0].as_str().unwrap().ends_with("/server.py"));
    // The command of the new plugin is listed and runs from a chat text.
    assert!(penelope(&w, &["plugin", "commands", "greeter"]).contains("/greeter:greet NAME"));
    let (code, out, _) = ask(&w, "/greeter:greet Ada", None);
    assert_eq!(code, 0, "{}", out);
    let prompt = w.seen.lock().unwrap()[2].body["messages"].to_string();
    assert!(prompt.contains("Greet Ada warmly.") && prompt.contains("Plugin command /greeter:greet"), "{}", prompt);
    let _ = (&w.address,);
}

#[test]
fn without_a_person_or_with_a_no_nothing_is_installed() {
    let probe = tempdir_for_market("market-no");
    plugin(&probe.join("market/plugins"), "greeter");
    std::fs::create_dir_all(probe.join("market/.claude-plugin")).unwrap();
    std::fs::write(probe.join("market/.claude-plugin/marketplace.json"),
                   json!({"name": "demo-market", "plugins": [{"name": "greeter", "source": "./plugins/greeter"}]}).to_string()).unwrap();
    let extra = json!({"marketplace_dirs": [probe.join("market").to_string_lossy()]});
    // No dialog can open: `penelope ask` without a question folder.
    let w = world("nobody", vec![tool_call("plugin_install", json!({"target": "greeter"})), text("could not install")], extra.clone());
    let (code, out, asked) = ask(&w, "install greeter", None);
    assert_eq!(code, 0, "{}", out);
    assert!(asked.is_empty());
    assert!(tool_message(&w, 1).starts_with("NOT installed. No dialog and no terminal") && tool_message(&w, 1).contains("penelope plugin install greeter"), "{}", tool_message(&w, 1));
    assert!(registry(&w)["plugins"].as_array().unwrap().is_empty());
    // The person says No.
    let w = world("no", vec![tool_call("plugin_install", json!({"target": "greeter"})), text("the person declined")], extra);
    let (code, out, asked) = ask(&w, "install greeter", Some("No"));
    assert_eq!(code, 0, "{}", out);
    assert_eq!(asked.len(), 1);
    assert!(tool_message(&w, 1).contains("did not agree"), "{}", tool_message(&w, 1));
    assert!(registry(&w)["plugins"].as_array().unwrap().is_empty());
    assert!(!w.dir.join("home").exists() || std::fs::read_dir(w.dir.join("home")).unwrap().count() == 0, "the staged folder is gone");
}

#[test]
fn a_git_link_installs_after_the_yes_and_a_second_yes_allows_the_tools() {
    let probe = tempdir_for_market("git");
    let repo = plugin(&probe.join("remotes"), "from-git");
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let url = format!("file://{}", repo.display());
    let w = world("git", vec![tool_call("plugin_install", json!({"target": url})), text("done")], json!({"plugin_install": {"any_url": true}, "marketplace_dirs": []}));
    let (code, out, asked) = ask(&w, "install from this repository", Some("Install and allow its tools"));
    assert_eq!(code, 0, "{}", out);
    assert!(asked[0].contains("commit:") && asked[0].contains("link file://"), "{}", asked[0]);
    let reg = registry(&w);
    assert_eq!((reg["plugins"][0]["name"].as_str(), reg["plugins"][0]["allow"].as_bool()), (Some("from-git"), Some(true)), "{}", reg);
    assert!(reg["plugins"][0]["commit"].as_str().map(|c| c.len() >= 40).unwrap_or(false), "the commit is pinned: {}", reg);
    // Without the config switch a file link from the model is refused before anything is fetched.
    let w = world("git-refused", vec![tool_call("plugin_install", json!({"target": url})), text("refused")], json!({"marketplace_dirs": []}));
    let (code, _, asked) = ask(&w, "install from this repository", Some("Install, tools denied"));
    assert_eq!(code, 0);
    assert!(asked.is_empty() && tool_message(&w, 1).contains("not an https link on github.com"), "{}", tool_message(&w, 1));
}

fn tempdir_for_market(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-plugin-chat-src-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Runs `penelope ask` on a pseudo-terminal made by `script`, with `typed` as the keys of the person.
fn ask_on_terminal(w: &World, prompt: &str, typed: &str) -> (i32, String) {
    use std::io::Write;
    let exe = env!("CARGO_BIN_EXE_penelope");
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let line = format!("{} --root {} ask {}", quote(exe), quote(w.dir.join(".penelope").to_str().unwrap()), quote(prompt));
    let mut child = Command::new("script")
        .args(["-q", "-e", "-f", "-c", &line, "/dev/null"])
        .env("PENELOPE_PLUGIN_CHAT_KEY", "test-key-plugin-chat-0123456789").env("HOME", &w.dir).env("PENELOPE_HOME", w.dir.join("phome"))
        .env_remove("ANTHROPIC_API_KEY").env_remove("PENELOPE_ASK_DIR").env_remove("PENELOPE_APPROVE_DIR").env_remove("PENELOPE_TERMINAL")
        .current_dir(&w.dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    // The keys wait in the line buffer of the terminal until the prompt reads them.
    child.stdin.as_mut().unwrap().write_all(typed.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (out.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

// The test drives a real pseudo-terminal with util-linux `script -qfc`. BSD `script` on macOS takes other flags and
// Windows has none; the y/N logic itself is covered by the unit tests in ask.rs and marketplace.rs on every platform.
#[cfg(target_os = "linux")]
#[test]
fn on_a_terminal_penelope_ask_asks_y_n_and_installs_after_a_y() {
    if Command::new("script").arg("--version").output().is_err() { return; }
    for (tag, typed, installed) in [("pty-y", "y\n", true), ("pty-n", "\n", false)] {
        let probe = tempdir_for_market(tag);
        plugin(&probe.join("market/plugins"), "greeter");
        std::fs::create_dir_all(probe.join("market/.claude-plugin")).unwrap();
        std::fs::write(probe.join("market/.claude-plugin/marketplace.json"),
                       json!({"name": "demo-market", "plugins": [{"name": "greeter", "source": "./plugins/greeter"}]}).to_string()).unwrap();
        let w = world(tag, vec![tool_call("plugin_install", json!({"target": "greeter"})), text("done")],
                      json!({"marketplace_dirs": [probe.join("market").to_string_lossy()]}));
        let (code, out) = ask_on_terminal(&w, "install greeter", typed);
        assert_eq!(code, 0, "{}", out);
        assert!(out.contains("Penelope wants to install the plugin greeter") && out.contains("[y/N]"), "{}", out);
        let said = tool_message(&w, 1);
        if installed {
            assert!(said.contains("plugin greeter registered"), "{}", said);
            assert_eq!(registry(&w)["plugins"][0]["name"].as_str(), Some("greeter"));
        } else {
            assert!(said.starts_with("NOT installed") && said.contains("did not agree"), "{}", said);
            assert!(registry(&w)["plugins"].as_array().unwrap().is_empty());
        }
    }
}
