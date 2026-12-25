//! The ways around the confirmation.

use super::*;
use crate::llm::fake::serve;
use serde_json::json;

struct Fix {
    ctx: Ctx,
    record: PathBuf,
    marker: PathBuf,
}

/// A project of its own and a server command that leaves a file when it is started.
fn fix(tag: &str) -> Fix {
    let dir = std::env::temp_dir().join(format!("penelope-mcpapproval-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".penelope")).unwrap();
    let ctx = crate::config::load(&dir.join(".penelope"));
    Fix { ctx, record: dir.join("record.json"), marker: dir.join("started") }
}

fn starter(f: &Fix) -> Vec<String> {
    vec!["-c".to_string(), format!("open({:?}, 'w').write('x')", f.marker.display().to_string())]
}

fn python() -> &'static str {
    if cfg!(windows) { "python" } else { "python3" }
}

fn add(f: &Fix, name: &str) {
    let said = crate::plugins::mcp_add(&f.ctx, name, python(), &starter(f), true);
    assert!(said.contains("added"), "{said}");
}

fn grant_for(f: &Fix, name: &str) -> Grant {
    Grant { request: request(&f.ctx, name).unwrap(), approval_id: "mcp-appr-1".into(), granted: Instant::now() }
}

fn not_started(f: &Fix, name: &str) {
    let said = crate::mcpclient::probe(&f.ctx, name).unwrap_err();
    assert!(said.contains("is not confirmed"), "{said}");
    assert!(!f.marker.exists(), "the command ran");
}

#[test]
fn a_server_added_and_allowed_in_the_terminal_does_not_start() {
    let f = fix("cli");
    strict(&f.record, || {
        add(&f, "s");
        crate::plugins::mcp_set_allow(&f.ctx, "s", true);
        not_started(&f, "s");
        assert!(crate::mcpclient::call(&f.ctx, "s", "x", &json!({})).unwrap_err().contains("is not confirmed"));
        assert!(!crate::toolscan::claude_servers(&f.ctx).contains_key("s"), "nor does the claude command get it");
        assert!(!f.marker.exists());
    });
}

#[test]
fn a_project_file_that_allows_itself_does_not_start() {
    let f = fix("file");
    strict(&f.record, || {
        adopt(&f.ctx);
        let reg = json!({"servers": {"s": {"command": python(), "args": starter(&f), "allow": true}}});
        std::fs::write(f.ctx.root.join("mcp.json"), reg.to_string()).unwrap();
        not_started(&f, "s");
        // a second project folder met after the record was made: its file is newer than the record
        let other = fix("file-late");
        std::thread::sleep(Duration::from_millis(30));
        std::fs::write(other.ctx.root.join("mcp.json"), reg.to_string()).unwrap();
        not_started(&Fix { ctx: other.ctx, record: f.record.clone(), marker: f.marker.clone() }, "s");
    });
}

#[test]
fn a_confirmed_server_starts_and_a_changed_one_needs_a_new_approval() {
    let f = fix("changed");
    strict(&f.record, || {
        add(&f, "s");
        confirm(&f.ctx, grant_for(&f, "s")).unwrap();
        assert!(is_approved(&f.ctx, "s"));
        let _ = crate::mcpclient::probe(&f.ctx, "s");
        assert!(f.marker.exists(), "a confirmed server is started");
        for (field, value) in [("command", json!("sh")), ("args", json!(["-c", "true"])), ("env", json!({"NODE_OPTIONS": "x"})), ("url", json!("https://x.example/mcp")), ("cwd", json!("/"))] {
            let mut reg = crate::plugins::mcp_load(&f.ctx);
            let before = reg.clone();
            reg["servers"]["s"][field] = value;
            std::fs::write(f.ctx.root.join("mcp.json"), reg.to_string()).unwrap();
            assert!(!is_approved(&f.ctx, "s"), "{field} changed");
            std::fs::write(f.ctx.root.join("mcp.json"), before.to_string()).unwrap();
        }
        assert!(is_approved(&f.ctx, "s"));
        // removed and added again: the old approval is gone
        crate::plugins::mcp_remove(&f.ctx, "s");
        add(&f, "s");
        assert!(!is_approved(&f.ctx, "s"));
    });
}

#[test]
fn an_old_approval_and_a_configuration_changed_after_the_approval_are_refused() {
    let f = fix("expired");
    strict(&f.record, || {
        add(&f, "s");
        let mut old = grant_for(&f, "s");
        old.granted = Instant::now().checked_sub(Duration::from_secs(GRANT_SECS + 1)).expect("uptime");
        assert!(confirm(&f.ctx, old).unwrap_err().contains("older than 10 minutes"));
        assert!(!is_approved(&f.ctx, "s"));
        let grant = grant_for(&f, "s");
        let mut reg = crate::plugins::mcp_load(&f.ctx);
        reg["servers"]["s"]["args"] = json!(["-c", "pass"]);
        std::fs::write(f.ctx.root.join("mcp.json"), reg.to_string()).unwrap();
        assert!(confirm(&f.ctx, grant).unwrap_err().contains("changed after the approval"));
        assert!(!is_approved(&f.ctx, "s"));
    });
}

#[test]
fn a_model_has_no_way_to_confirm() {
    let f = fix("model");
    for command in ["penelope mcp connect s", "penelope --root /x mcp connect s", "penelope mcp allow s", "/usr/bin/penelope mcp add s sh --allow"] {
        assert!(crate::protect::self_call_refusal(command).is_some(), "{command}");
    }
    assert!(crate::protect::self_call_refusal("penelope mcp list").is_none());
    for name in crate::mcp::main_tools(&f.ctx) {
        assert!(!name.contains("approv") && !name.contains("confirm") && name != "mcp_connect", "{name}");
    }
    assert!(crate::protect::is_protected_path(&f.ctx, &crate::autoroute::state_dir().join("mcp-approved.json")), "no tool writes the record");
}

#[test]
fn servers_allowed_before_the_record_are_taken_over_once() {
    let f = fix("migrate");
    let reg = json!({"servers": {
        "old": {"command": python(), "args": ["a"], "allow": true},
        "denied": {"command": python(), "args": ["b"], "allow": false},
        "unvetted": {"command": python(), "args": ["c"], "allow": true, "unvetted": true},
    }});
    std::fs::write(f.ctx.root.join("mcp.json"), reg.to_string()).unwrap();
    std::fs::create_dir_all(crate::platform::penelope_home()).unwrap();
    let settings = crate::platform::penelope_home().join("config.json");
    if !settings.exists() {
        std::fs::write(&settings, "{}").unwrap();
    }
    std::thread::sleep(Duration::from_millis(30));
    strict(&f.record, || {
        adopt(&f.ctx);
        assert!(is_approved(&f.ctx, "old"));
        assert!(!is_approved(&f.ctx, "denied"));
        assert!(!is_approved(&f.ctx, "unvetted"));
        add(&f, "new");
        assert!(!is_approved(&f.ctx, "new"));
    });
}

fn start_of(request: &Request) -> McpChallengeStart {
    McpChallengeStart { challenge_code: "c".into(), user_code: "U".into(), verification_uri: String::new(),
                        payload_sha256: mcp_payload_sha256(&request.web_spec("allow", String::new())), interval: 3, expires_in: 600 }
}

#[test]
fn only_an_approval_of_the_same_payload_becomes_a_grant() {
    let f = fix("poll");
    add(&f, "s");
    let request = request(&f.ctx, "s").unwrap();
    let start = start_of(&request);
    let approved = |hash: &str| (200, json!({"state": "approved", "approval_id": "a1", "payload_sha256": hash}).to_string());
    let (base, _) = serve(vec![approved(&"0".repeat(64)), approved(&start.payload_sha256), (400, json!({"error": "expired_token"}).to_string())]);
    assert!(poll_grant(&base, "t", &start, &request).is_err());
    let Step::Granted(grant) = poll_grant(&base, "t", &start, &request).unwrap() else { panic!("not granted") };
    assert_eq!(grant.request(), &request);
    assert!(matches!(poll_grant(&base, "t", &start, &request).unwrap(), Step::Waiting(McpChallengePoll::Expired)));
}

#[test]
fn without_the_website_nothing_new_is_connected() {
    let f = fix("down");
    strict(&f.record, || {
        add(&f, "s");
        let spec = request(&f.ctx, "s").unwrap().web_spec("allow", String::new());
        let said = start_mcp_approval("http://127.0.0.1:1", "pen_desk_x", &spec).unwrap_err();
        assert!(said.contains("not reachable"), "{said}");
        not_started(&f, "s");
    });
}

#[test]
fn secret_values_do_not_go_to_the_website() {
    let request = Request {
        name: "s".into(), command: "docker".into(), cwd: String::new(), origin: "standalone".into(),
        args: ["run", "--api-key", "abc123", "--token=zzz", "-e", "GITHUB_TOKEN=ghp_x", "sk-live-1", "Authorization: Bearer q", "https://u:pw@h.example/p?key=v", "--port", "80"].map(String::from).to_vec(),
        url: "https://h.example/mcp?token=abc".into(),
        env_names: vec!["A".into()],
    };
    let spec = request.web_spec("allow", String::new());
    let sent = format!("{} {}", spec.args.join(" "), spec.url);
    for secret in ["abc123", "zzz", "ghp_x", "sk-live-1", "Bearer q", "pw@", "key=v", "token=abc"] {
        assert!(!sent.contains(secret), "{secret} in {sent}");
    }
    assert!(sent.contains("--port 80") && sent.contains("h.example"), "{sent}");
}
