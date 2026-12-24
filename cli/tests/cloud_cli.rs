//! End-to-end proof for the hosted factories without the real backend and without a real scheduler.
//!
//! A small TCP server plays the Laertes backend and records every request. `HOME` and `XDG_CONFIG_HOME` point into a
//! temporary folder, so the key file and the unit files stay there. A fake `systemctl` that always succeeds sits first
//! on `PATH`, so no systemd timer is armed.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const KEY: &str = "lae_abcdefghijABCDEFGHIJ0123456789klmnopqrst";
const TOKEN: &str = "lai_abcdefghijABCDEFGHIJ0123456789klmnopqrst";

#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    auth: String,
    body: Value,
}

struct Backend {
    address: String,
    seen: Arc<Mutex<Vec<Req>>>,
    routes: Arc<Mutex<HashMap<String, (u16, String)>>>,
}

impl Backend {
    fn start() -> Backend {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let routes: Arc<Mutex<HashMap<String, (u16, String)>>> = Arc::new(Mutex::new(HashMap::new()));
        let (log, table) = (seen.clone(), routes.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let mut reader = BufReader::new(stream);
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let (mut auth, mut length) = (String::new(), 0usize);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    let lower = line.trim().to_lowercase();
                    if let Some(n) = lower.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap_or(0);
                    }
                    if lower.starts_with("authorization:") {
                        auth = line.trim()["authorization:".len()..].trim().to_string();
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let mut parts = first.split_whitespace();
                let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
                log.lock().unwrap().push(Req { method: method.clone(), path: path.clone(), auth,
                                               body: serde_json::from_slice(&body).unwrap_or(Value::Null) });
                let (status, reply) = table.lock().unwrap().get(&format!("{} {}", method, path)).cloned()
                    .unwrap_or((404, json!({"error": "no such route"}).to_string()));
                let mut stream = reader.into_inner();
                let _ = write!(stream, "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                               status, reply.len(), reply);
                let _ = stream.flush();
            }
        });
        Backend { address, seen, routes }
    }

    fn route(&self, method: &str, path: &str, status: u16, body: Value) {
        self.routes.lock().unwrap().insert(format!("{} {}", method, path), (status, body.to_string()));
    }

    fn requests(&self, method: &str, path: &str) -> Vec<Req> {
        self.seen.lock().unwrap().iter().filter(|r| r.method == method && r.path == path).cloned().collect()
    }
}

struct Env {
    dir: PathBuf,
    home: PathBuf,
    root: PathBuf,
}

fn env(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("penelope-cloud-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let home = dir.join("home");
    let root = dir.join("work/.penelope");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    // A systemctl that succeeds and does nothing: the factory code installs and removes timers through it.
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = bin.join("systemctl");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    Env { dir, home, root }
}

fn base_profile(root: &Path, name: &str) {
    std::fs::create_dir_all(root.join("clusters/profiles")).unwrap();
    std::fs::write(root.join("clusters/profiles").join(format!("{}.json", name)), format!(r#"{{
        "name": "{}",
        "workers": [{{"name": "tick", "role": "worker", "model": "main", "task": "Append one line to the tick file."}}],
        "validator": {{"name": "check", "role": "judge", "model": "judge", "task": "Check the tick file."}},
        "max_models": 2, "max_steps": 3, "retries": 0, "worktree": false
    }}"#, name)).unwrap();
}

/// Runs the binary with the fake backend. `extra` sets more environment variables; `stdin` is piped in.
fn run(e: &Env, backend: Option<&Backend>, extra: &[(&str, &str)], stdin: Option<&str>, args: &[&str]) -> (bool, String, String) {
    let path = format!("{}:{}", e.dir.join("bin").display(), std::env::var("PATH").unwrap_or_default());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_penelope"));
    cmd.args(["--root", e.root.to_str().unwrap()]).args(args)
        .env("HOME", &e.home).env("XDG_CONFIG_HOME", e.home.join(".config")).env("PATH", path)
        .env_remove("LAERTES_API_KEY").env_remove("LAERTES_AGENT_TOKEN").env_remove("LAERTES_API").env_remove("PENELOPE_HOME")
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.env("LC_ALL", "C");          // the texts follow the locale of the person; the expected words here are English
    cmd.env("LAERTES_SERVER_ENABLED", "1");          // the cloud commands answer "not active yet" while the switch is off
    if let Some(b) = backend { cmd.env("LAERTES_API", &b.address); }
    for (k, v) in extra { cmd.env(k, v); }
    let mut child = cmd.spawn().unwrap();
    if let Some(text) = stdin {
        child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
}

fn account() -> Value {
    json!({
        "plan": {"slug": "cloud-s", "name": "Cloud S", "kind": "hosted", "max_factories": 5, "monthly_tokens": 2000000, "max_apps": 3},
        "usage": {"month": "2026-12", "laertes_tokens": 1200, "limit": 2000000, "remaining": 1998800},
        "instances": [{"id": "i-1", "status": "running", "host": "h1.example", "vcpu": 2, "ram_gb": 4, "region": "fsn", "created_at": "2026-12-01"}],
        "factories": [{"name": "news", "goal": "g", "profile": "solo", "every": "3h", "at": null, "cron": null, "desired": "running", "state": "armed",
                       "message": "", "runs": 4, "last_run": null, "updated_at": "2026-12-01"}]
    })
}

#[test]
fn help_names_the_cloud_commands() {
    let e = env("help");
    let (ok, out, err) = run(&e, None, &[], None, &["--help"]);
    assert!(ok, "{} {}", out, err);
    for want in ["penelope cloud login|logout|status|plans|factories", "penelope cloud factory stop|start|rm NAME", "penelope cloud agent [--once]", "--cloud"] {
        assert!(out.contains(want), "{} missing", want);
    }
    let (ok, out, _) = run(&e, None, &[], None, &["cloud", "help"]);
    assert!(ok && out.contains("LAERTES_API_KEY") && out.contains("LAERTES_AGENT_TOKEN"), "{}", out);
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[cfg(unix)]
#[test]
fn login_reads_stdin_checks_the_account_saves_0600_and_logout_deletes() {
    use std::os::unix::fs::PermissionsExt;
    let e = env("login");
    let b = Backend::start();
    b.route("GET", "/api/v1/cloud", 200, account());
    let file = e.home.join(".config/penelope/cloud.json");
    let (ok, _, err) = run(&e, Some(&b), &[], Some("nonsense\n"), &["cloud", "login"]);
    assert!(!ok && err.contains("not a Laertes key") && !file.exists(), "{}", err);
    assert!(b.requests("GET", "/api/v1/cloud").is_empty(), "a malformed key must not reach the server");
    let (ok, out, err) = run(&e, Some(&b), &[], Some(&format!("{}\n", KEY)), &["cloud", "login"]);
    assert!(ok, "{} {}", out, err);
    assert!(out.contains("lae_abcdefgh...") && !out.contains(KEY) && !err.contains(KEY), "{} {}", out, err);
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(b.requests("GET", "/api/v1/cloud")[0].auth, format!("Bearer {}", KEY));
    let (ok, out, _) = run(&e, Some(&b), &[], None, &["cloud", "logout"]);
    assert!(ok && out.contains("deleted") && !file.exists(), "{}", out);
    let (ok, _, err) = run(&e, Some(&b), &[], None, &["cloud", "status"]);
    assert!(!ok && err.contains("penelope cloud login"), "{}", err);
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn a_refused_key_is_not_saved() {
    let e = env("refused");
    let b = Backend::start();
    b.route("GET", "/api/v1/cloud", 401, json!({"error": "Unknown key."}));
    let (ok, _, err) = run(&e, Some(&b), &[], Some(&format!("{}\n", KEY)), &["cloud", "login"]);
    assert!(!ok && err.contains("Unknown key."), "{}", err);
    assert!(!e.home.join(".config/penelope/cloud.json").exists());
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn status_prints_plan_tokens_apps_instances_and_factories() {
    let e = env("status");
    let b = Backend::start();
    b.route("GET", "/api/v1/cloud", 200, account());
    let (ok, out, err) = run(&e, Some(&b), &[("LAERTES_API_KEY", KEY)], None, &["cloud", "status"]);
    assert!(ok, "{} {}", out, err);
    for want in ["Cloud S", "apps: 3 planned", "used 1200 of 2000000", "1998800 left", "i-1", "h1.example", "news", "every 3h", "armed", "lae_abcdefgh..."] {
        assert!(out.contains(want), "{} missing in\n{}", want, out);
    }
    assert!(!out.contains(KEY));
    assert_eq!(b.requests("GET", "/api/v1/cloud")[0].auth, format!("Bearer {}", KEY));
    b.route("GET", "/api/v1/cloud/factories", 200, json!({"factories": account()["factories"]}));
    let (ok, out, _) = run(&e, Some(&b), &[("LAERTES_API_KEY", KEY)], None, &["cloud", "factories"]);
    assert!(ok && out.contains("Hosted factories (1)") && out.contains("news"), "{}", out);
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn status_prints_the_credits_of_the_last_messages_api_answer() {
    let e = env("status-credits");
    let b = Backend::start();
    b.route("GET", "/api/v1/cloud", 200, account());
    let (ok, out, err) = run(&e, Some(&b), &[("LAERTES_API_KEY", KEY)], None, &["cloud", "status"]);
    assert!(ok && out.contains("Credits (Messages API): no answer seen yet"), "{} {}", out, err);
    // the last process stored its last answer; the status of a new process shows it
    let seen = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    std::fs::create_dir_all(e.home.join(".penelope")).unwrap();
    std::fs::write(e.home.join(".penelope/laertes-quota.json"), json!({
        "state": "warn", "left_5h": 300, "left_7d": "unlimited", "left_month": 90000, "reset_5h": seen + 3000, "reset_7d": 0,
        "reset_month": seen + 900000, "payg_spent": 40, "payg_limit": 500, "region": "eu", "reason": "", "request_id": "req_9",
        "model": "deepseek-v4.1-flash", "seen_at": seen}).to_string()).unwrap();
    let (ok, out, err) = run(&e, Some(&b), &[("LAERTES_API_KEY", KEY)], None, &["cloud", "status"]);
    assert!(ok, "{} {}", out, err);
    for want in ["state warn", "model deepseek-v4.1-flash", "region eu", "300 left", "unlimited left", "90000 left", "(in 50 min)", "40 of 500 credits spent", "request req_9"] {
        assert!(out.contains(want), "{} missing in\n{}", want, out);
    }
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn plans_need_no_key_and_show_apps() {
    let e = env("plans");
    let b = Backend::start();
    b.route("GET", "/api/v1/plans", 200, json!({"currency": "EUR", "vat_included": true, "orderable": false, "plans": [
        {"slug": "cloud-s", "name": "Cloud S", "kind": "hosted", "price_cents": 2900, "price_text": "29 EUR / month", "monthly_tokens": 2000000,
         "vcpu": 2, "ram_gb": 4, "max_factories": 5, "max_apps": 3, "desktop": false, "description": "Small.", "features": ["5 factories"]},
        {"slug": "free", "name": "Free", "kind": "local", "price_cents": 0, "price_text": "0 EUR", "monthly_tokens": 0, "vcpu": null, "ram_gb": null,
         "max_factories": 0, "max_apps": null, "desktop": false, "description": "", "features": []}]}));
    let (ok, out, err) = run(&e, Some(&b), &[], None, &["cloud", "plans"]);
    assert!(ok, "{} {}", out, err);
    assert!(out.contains("29 EUR / month incl. VAT") && out.contains("apps: 3 planned") && out.contains("apps: none planned"), "{}", out);
    assert_eq!(b.requests("GET", "/api/v1/plans")[0].auth, "", "plans are public");
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn factory_new_cloud_posts_the_normalized_body() {
    let e = env("new");
    let b = Backend::start();
    b.route("POST", "/api/v1/cloud/factories", 201, json!({"name": "news", "every": "3h", "state": "pending"}));
    let k = [("LAERTES_API_KEY", KEY)];
    let (ok, out, err) = run(&e, Some(&b), &k, None, &["factory", "new", "news", "--cloud", "--every", "3H", "--goal", "read the news", "--profile", "research"]);
    assert!(ok, "{} {}", out, err);
    assert!(out.contains("hosted factory news created"), "{}", out);
    let sent = b.requests("POST", "/api/v1/cloud/factories");
    assert_eq!(sent[0].body, json!({"name": "news", "goal": "read the news", "profile": "research", "every": "3h"}));
    assert_eq!(sent[0].auth, format!("Bearer {}", KEY));
    // No profile and a cron schedule: the profile key is left out and the cron is stored with numbers.
    let (ok, out, err) = run(&e, Some(&b), &k, None, &["factory", "new", "daily", "--cloud", "--cron", "0 9 * * mon-fri", "--goal", "report"]);
    assert!(ok, "{} {}", out, err);
    assert_eq!(b.requests("POST", "/api/v1/cloud/factories")[1].body, json!({"name": "daily", "goal": "report", "cron": "0 9 * * 1-5"}));
    // Nothing local was written.
    assert!(!e.root.join("factories.json").exists());
    // Local validation never reaches the server.
    let (ok, _, err) = run(&e, Some(&b), &k, None, &["factory", "new", "bad", "--cloud", "--every", "1s", "--goal", "x"]);
    assert!(!ok && err.contains("at least"), "{}", err);
    let (ok, _, err) = run(&e, Some(&b), &k, None, &["factory", "new", "bad", "--cloud", "--goal", "x"]);
    assert!(!ok && err.contains("give one of"), "{}", err);
    assert_eq!(b.requests("POST", "/api/v1/cloud/factories").len(), 2);
    // --dry shows the body and sends nothing.
    let (ok, out, _) = run(&e, Some(&b), &k, None, &["factory", "new", "dry", "--cloud", "--at", "9:5", "--goal", "x", "--dry"]);
    assert!(ok && out.contains("\"at\": \"09:05\"") && out.contains("nothing sent"), "{}", out);
    assert_eq!(b.requests("POST", "/api/v1/cloud/factories").len(), 2);
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn backend_errors_map_to_plain_messages() {
    let e = env("errors");
    let b = Backend::start();
    let k = [("LAERTES_API_KEY", KEY)];
    let args = ["factory", "new", "news", "--cloud", "--every", "3h", "--goal", "g"];
    b.route("POST", "/api/v1/cloud/factories", 402, json!({"error": "A hosted plan is needed."}));
    let (ok, _, err) = run(&e, Some(&b), &k, None, &args);
    assert!(!ok && err.contains("A hosted plan is needed.") && err.contains("https://62-83-75-122.sslip.io/#/pricing") && err.contains("penelope cloud plans"), "{}", err);
    b.route("POST", "/api/v1/cloud/factories", 409, json!({"error": "A factory named news exists."}));
    let (ok, _, err) = run(&e, Some(&b), &k, None, &args);
    assert!(!ok && err.contains("A factory named news exists.") && err.contains("NOT created"), "{}", err);
    b.route("POST", "/api/v1/cloud/factories", 403, json!({"error": "The plan allows 5 factories."}));
    let (ok, _, err) = run(&e, Some(&b), &k, None, &args);
    assert!(!ok && err.contains("The plan allows 5 factories."), "{}", err);
    // No key at all.
    let (ok, _, err) = run(&e, Some(&b), &[], None, &args);
    assert!(!ok && err.contains("penelope cloud login"), "{}", err);
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn cloud_factory_verbs_call_the_right_routes() {
    let e = env("verbs");
    let b = Backend::start();
    let k = [("LAERTES_API_KEY", KEY)];
    for (method, path) in [("POST", "/api/v1/cloud/factories/news/stop"), ("POST", "/api/v1/cloud/factories/news/start"), ("DELETE", "/api/v1/cloud/factories/news")] {
        b.route(method, path, 200, json!({"name": "news"}));
    }
    for verb in ["stop", "start", "rm"] {
        let (ok, out, err) = run(&e, Some(&b), &k, None, &["cloud", "factory", verb, "news"]);
        assert!(ok, "{} {} {}", verb, out, err);
    }
    let seen: Vec<String> = b.seen.lock().unwrap().iter().map(|r| format!("{} {}", r.method, r.path)).collect();
    assert_eq!(seen, ["POST /api/v1/cloud/factories/news/stop", "POST /api/v1/cloud/factories/news/start", "DELETE /api/v1/cloud/factories/news"]);
    b.route("POST", "/api/v1/cloud/factories/ghost/stop", 404, json!({"error": "No factory ghost."}));
    let (ok, _, err) = run(&e, Some(&b), &k, None, &["cloud", "factory", "stop", "ghost"]);
    assert!(!ok && err.contains("No factory ghost."), "{}", err);
    let _ = std::fs::remove_dir_all(&e.dir);
}

fn sync(b: &Backend, factories: Value) {
    b.route("GET", "/api/v1/cloud/agent/sync", 200, json!({"instance": {"id": 1}, "poll_seconds": 60, "factories": factories}));
    b.route("POST", "/api/v1/cloud/agent/report", 200, json!({"accepted": 1}));
}

fn last_report(b: &Backend) -> Value {
    b.requests("POST", "/api/v1/cloud/agent/report").last().expect("no report posted").body.clone()
}

fn registry(e: &Env) -> Value {
    serde_json::from_str(&std::fs::read_to_string(e.root.join("factories.json")).unwrap_or_else(|_| "{\"factories\": []}".into())).unwrap()
}

fn entry(e: &Env, name: &str) -> Option<Value> {
    registry(e)["factories"].as_array().unwrap().iter().find(|f| f["name"] == name).cloned()
}

#[cfg(target_os = "linux")]
#[test]
fn the_agent_creates_recreates_stops_and_removes_local_factories_and_reports() {
    let e = env("agent");
    base_profile(&e.root, "base");
    let b = Backend::start();
    let a = [("LAERTES_AGENT_TOKEN", TOKEN)];
    let go = |b: &Backend| run(&e, Some(b), &a, None, &["cloud", "agent", "--once"]);
    let wanted = |goal: &str, every: &str, desired: &str| json!({"name": "news", "goal": goal, "profile": "base", "every": every, "at": null, "cron": null, "desired": desired});

    // 1. A new factory is created and its timer installed.
    sync(&b, json!([wanted("read the news", "3h", "running")]));
    let (ok, out, err) = go(&b);
    assert!(ok, "{} {}", out, err);
    let f = entry(&e, "news").expect("factory not created");
    assert_eq!((f["goal"].as_str(), f["every"].as_str(), f["armed"].as_bool()), (Some("read the news"), Some("3h"), Some(true)), "{}", f);
    assert!(e.home.join(".config/systemd/user/penelope-factory-news.timer").is_file(), "no unit file");
    let r = last_report(&b);
    assert_eq!(r["client_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!((r["factories"][0]["name"].as_str(), r["factories"][0]["state"].as_str(), r["factories"][0]["runs"].as_u64()), (Some("news"), Some("armed"), Some(0)), "{}", r);
    assert_eq!(b.requests("GET", "/api/v1/cloud/agent/sync")[0].auth, format!("Bearer {}", TOKEN));
    let owned: Value = serde_json::from_str(&std::fs::read_to_string(e.root.join("cloud-agent.json")).unwrap()).unwrap();
    assert_eq!(owned["names"], json!(["news"]));

    // 2. The same wish again changes nothing.
    let created = f["created"].clone();
    let (ok, _, err) = go(&b);
    assert!(ok, "{}", err);
    assert_eq!(entry(&e, "news").unwrap()["created"], created, "an unchanged factory was recreated");

    // 3. A changed goal removes and recreates it. Runs and last run of the local registry go into the report.
    let mut reg = registry(&e);
    reg["factories"][0]["runs"] = json!(7);
    std::fs::write(e.root.join("factories.json"), reg.to_string()).unwrap();
    sync(&b, json!([wanted("read the news and summarize", "3h", "running")]));
    let (ok, _, err) = go(&b);
    assert!(ok, "{}", err);
    let f = entry(&e, "news").unwrap();
    assert_eq!((f["goal"].as_str(), f["armed"].as_bool(), f["runs"].as_u64()), (Some("read the news and summarize"), Some(true), Some(0)), "{}", f);
    // A changed schedule recreates it too.
    sync(&b, json!([wanted("read the news and summarize", "6h", "running")]));
    let (ok, _, err) = go(&b);
    assert!(ok, "{}", err);
    assert_eq!(entry(&e, "news").unwrap()["every"], "6h");

    // 4. desired stopped: the timer is off, the factory stays.
    let mut reg = registry(&e);
    reg["factories"][0]["runs"] = json!(5);
    reg["factories"][0]["last_run"] = json!(1_700_000_000u64);
    reg["factories"][0]["last_result"] = json!("exit 0");
    std::fs::write(e.root.join("factories.json"), reg.to_string()).unwrap();
    sync(&b, json!([wanted("read the news and summarize", "6h", "stopped")]));
    let (ok, _, err) = go(&b);
    assert!(ok, "{}", err);
    assert_eq!(entry(&e, "news").unwrap()["armed"], false);
    assert!(!e.home.join(".config/systemd/user/penelope-factory-news.timer").exists());
    let r = last_report(&b);
    assert_eq!((r["factories"][0]["state"].as_str(), r["factories"][0]["runs"].as_u64(), r["factories"][0]["last_run"].as_u64()), (Some("stopped"), Some(5), Some(1_700_000_000)), "{}", r);
    assert_eq!(r["factories"][0]["message"], "exit 0");

    // 5. desired running again re-arms the same factory.
    sync(&b, json!([wanted("read the news and summarize", "6h", "running")]));
    let (ok, _, err) = go(&b);
    assert!(ok, "{}", err);
    assert_eq!(entry(&e, "news").unwrap()["armed"], true);
    assert_eq!(last_report(&b)["factories"][0]["state"], "armed");

    // 6. desired deleted: gone from the registry and the profile, state removed.
    sync(&b, json!([wanted("read the news and summarize", "6h", "deleted")]));
    let (ok, _, err) = go(&b);
    assert!(ok, "{}", err);
    assert!(entry(&e, "news").is_none());
    assert!(!e.root.join("clusters/profiles/news.json").exists());
    assert_eq!(last_report(&b)["factories"][0]["state"], "removed");
    let owned: Value = serde_json::from_str(&std::fs::read_to_string(e.root.join("cloud-agent.json")).unwrap()).unwrap();
    assert_eq!(owned["names"], json!([]));
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[cfg(target_os = "linux")]
#[test]
fn the_agent_leaves_foreign_local_factories_alone_and_reports_collisions() {
    let e = env("collide");
    base_profile(&e.root, "base");
    let b = Backend::start();
    let (ok, out, err) = run(&e, None, &[], None, &["factory", "new", "mine", "--profile", "base", "--every", "1h", "--goal", "local work"]);
    assert!(ok, "{} {}", out, err);
    let before = entry(&e, "mine").unwrap();
    // The backend knows `mine` (a collision) and `fresh`. A broken one fails alone and does not stop the others.
    sync(&b, json!([
        {"name": "mine", "goal": "hosted", "profile": "base", "every": "3h", "desired": "running"},
        {"name": "fresh", "goal": "hosted", "profile": "nosuchprofile", "every": "3h", "desired": "running"},
        {"name": "ok", "goal": "hosted", "profile": "base", "at": "09:30", "desired": "running"},
    ]));
    let (ok, out, err) = run(&e, Some(&b), &[("LAERTES_AGENT_TOKEN", TOKEN)], None, &["cloud", "agent", "--once"]);
    assert!(ok, "{} {}", out, err);
    assert_eq!(entry(&e, "mine").unwrap(), before, "a local factory was changed");
    let r = last_report(&b);
    let by = |n: &str| r["factories"].as_array().unwrap().iter().find(|f| f["name"] == n).cloned().unwrap();
    assert_eq!(by("mine")["state"], "failed");
    assert!(by("mine")["message"].as_str().unwrap().contains("a local factory with this name exists"), "{}", r);
    assert_eq!(by("fresh")["state"], "failed");
    assert_eq!(by("ok")["state"], "armed");
    assert_eq!(entry(&e, "ok").unwrap()["at"], "09:30");
    // Even a delete wish does not remove a local factory the agent did not create.
    sync(&b, json!([{"name": "mine", "goal": "hosted", "profile": "base", "every": "3h", "desired": "deleted"}]));
    let (ok, _, err) = run(&e, Some(&b), &[("LAERTES_AGENT_TOKEN", TOKEN)], None, &["cloud", "agent", "--once"]);
    assert!(ok, "{}", err);
    assert!(entry(&e, "mine").is_some());
    assert_eq!(last_report(&b)["factories"][0]["state"], "failed");
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[cfg(target_os = "linux")]
#[test]
fn the_agent_removes_orphans_and_ignores_a_broken_owner_file() {
    let e = env("orphan");
    base_profile(&e.root, "base");
    let b = Backend::start();
    let a = [("LAERTES_AGENT_TOKEN", TOKEN)];
    let go = |b: &Backend| run(&e, Some(b), &a, None, &["cloud", "agent", "--once"]);
    let names = |e: &Env| -> Value { serde_json::from_str::<Value>(&std::fs::read_to_string(e.root.join("cloud-agent.json")).unwrap()).unwrap()["names"].clone() };
    let want = |name: &str| json!({"name": name, "goal": "work", "profile": "base", "every": "3h", "desired": "running"});

    let (ok, out, err) = run(&e, None, &[], None, &["factory", "new", "mine", "--profile", "base", "--every", "1h", "--goal", "local work"]);
    assert!(ok, "{} {}", out, err);
    sync(&b, json!([want("news"), want("other")]));
    let (ok, out, err) = go(&b);
    assert!(ok, "{} {}", out, err);
    assert_eq!(names(&e), json!(["news", "other"]));
    let unit = e.home.join(".config/systemd/user/penelope-factory-news.timer");
    assert!(unit.is_file());

    // The backend no longer lists `news`: its factory, timer and profile go, the name leaves the list. `mine` stays.
    sync(&b, json!([want("other")]));
    let (ok, out, err) = go(&b);
    assert!(ok, "{} {}", out, err);
    assert!(entry(&e, "news").is_none() && !unit.exists() && !e.root.join("clusters/profiles/news.json").exists());
    assert!(entry(&e, "other").is_some() && entry(&e, "mine").is_some());
    assert_eq!(names(&e), json!(["other"]));

    // An empty list removes the rest of the owned factories and still never touches a local one.
    sync(&b, json!([]));
    let (ok, _, err) = go(&b);
    assert!(ok, "{}", err);
    assert!(entry(&e, "other").is_none() && entry(&e, "mine").is_some());
    assert_eq!(names(&e), json!([]));

    // An answer without a list is no answer: nothing is removed and the round fails.
    sync(&b, json!([want("keep")]));
    assert!(go(&b).0);
    b.route("GET", "/api/v1/cloud/agent/sync", 200, json!({"poll_seconds": 60}));
    let (ok, _, err) = go(&b);
    assert!(!ok && err.contains("no factories list"), "{}", err);
    assert!(entry(&e, "keep").is_some());

    // An unreadable owner file counts as empty and does not block a new factory.
    std::fs::write(e.root.join("cloud-agent.json"), "{not json").unwrap();
    sync(&b, json!([want("fresh")]));
    let (ok, out, err) = go(&b);
    assert!(ok, "{} {}", out, err);
    assert_eq!(entry(&e, "fresh").unwrap()["armed"], true);
    assert_eq!(names(&e), json!(["fresh"]));
    std::fs::remove_file(e.root.join("cloud-agent.json")).unwrap();
    sync(&b, json!([want("fresh2")]));
    let (ok, _, err) = go(&b);
    assert!(ok, "{}", err);
    assert_eq!(entry(&e, "fresh2").unwrap()["armed"], true);

    // A delete wish for a name that is not here is a removal. For a local factory of the user it is a failure.
    sync(&b, json!([{"name": "ghost", "goal": "g", "desired": "deleted"}, {"name": "mine", "goal": "g", "desired": "deleted"}]));
    let (ok, _, err) = go(&b);
    assert!(ok, "{}", err);
    let r = last_report(&b);
    let by = |n: &str| r["factories"].as_array().unwrap().iter().find(|f| f["name"] == n).cloned().unwrap();
    assert_eq!(by("ghost")["state"], "removed");
    assert_eq!((by("mine")["state"].as_str(), by("mine")["message"].as_str().map(|m| m.contains("a local factory with this name exists"))), (Some("failed"), Some(true)));
    assert!(entry(&e, "mine").is_some());
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn the_address_comes_from_env_or_the_user_file_and_never_from_the_project() {
    let e = env("url");
    let (user_side, project_side) = (Backend::start(), Backend::start());
    user_side.route("GET", "/api/v1/plans", 200, json!({"plans": [], "orderable": false}));
    project_side.route("GET", "/api/v1/plans", 200, json!({"plans": [], "orderable": false}));
    // The project config names a server. It is ignored.
    std::fs::write(e.root.join("config.json"), json!({"cloud": {"url": project_side.address}}).to_string()).unwrap();
    // The user file names the other one.
    std::fs::create_dir_all(e.home.join(".config/penelope")).unwrap();
    std::fs::write(e.home.join(".config/penelope/cloud.json"), json!({"url": user_side.address}).to_string()).unwrap();
    let (ok, out, err) = run(&e, None, &[], None, &["cloud", "plans"]);
    assert!(ok, "{} {}", out, err);
    assert_eq!(user_side.requests("GET", "/api/v1/plans").len(), 1);
    assert!(project_side.requests("GET", "/api/v1/plans").is_empty(), "the project config redirected the client");
    // The environment wins over the file.
    let (ok, _, err) = run(&e, Some(&project_side), &[], None, &["cloud", "plans"]);
    assert!(ok, "{}", err);
    assert_eq!(project_side.requests("GET", "/api/v1/plans").len(), 1);
    // http to a foreign host is refused before any connection.
    let (ok, _, err) = run(&e, None, &[("LAERTES_API", "http://evil.example")], None, &["cloud", "plans"]);
    assert!(!ok && err.contains("https://"), "{}", err);
    let (ok, _, err) = run(&e, None, &[("LAERTES_API", "http://localhost.evil.example")], None, &["cloud", "status"]);
    assert!(!ok && err.contains("is refused"), "{}", err);
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn the_agent_needs_a_token_and_survives_a_network_error() {
    let e = env("agent-net");
    let (ok, _, err) = run(&e, None, &[], None, &["cloud", "agent", "--once"]);
    assert!(!ok && err.contains("LAERTES_AGENT_TOKEN"), "{}", err);
    let (ok, _, err) = run(&e, None, &[("LAERTES_AGENT_TOKEN", "lae_wrong")], None, &["cloud", "agent", "--once"]);
    assert!(!ok && err.contains("not an agent token"), "{}", err);
    // Nothing listens on port 1: one round fails with a message, no panic.
    let (ok, _, err) = run(&e, None, &[("LAERTES_AGENT_TOKEN", TOKEN), ("LAERTES_API", "http://127.0.0.1:1")], None, &["cloud", "agent", "--once"]);
    assert!(!ok && err.contains("cannot reach") && !err.contains("panicked"), "{}", err);
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn with_the_switch_off_the_cloud_commands_fail_with_one_message_and_touch_no_server() {
    let e = env("off");
    let b = Backend::start();
    for args in [vec!["cloud", "status"], vec!["cloud", "plans"], vec!["cloud", "factories"], vec!["cloud", "agent", "--once"],
                 vec!["factory", "new", "news", "--cloud", "--every", "3h", "--goal", "g"], vec!["provider", "use", "laertes"]] {
        let (ok, out, err) = run(&e, Some(&b), &[("LAERTES_SERVER_ENABLED", "0"), ("LAERTES_API_KEY", KEY), ("LAERTES_AGENT_TOKEN", TOKEN)], None, &args);
        assert!(!ok, "{:?} must fail: {} {}", args, out, err);
        assert!(err.contains("Laertes servers are not active yet") || out.contains("Laertes servers are not active yet"), "{:?}: {} {}", args, out, err);
    }
    assert!(b.seen.lock().unwrap().is_empty(), "the backend saw a request");
    let _ = std::fs::remove_dir_all(&e.dir);
}
