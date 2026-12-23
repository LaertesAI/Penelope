//! Penelope needs a signed-in account that the server does not lock. A test build switches the gate off, so these tests
//! switch it on with `PENELOPE_RELEASE_GATE=1`. A small TCP server plays the account server.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN: &str = "pen_desk_0123456789abcdef0123456789abcdef01234567";
/// The server never knows this one.
const STALE: &str = "pen_desk_ffffffffffffffffffffffffffffffffffffffff";

struct Server {
    address: String,
    asked: Arc<AtomicUsize>,
    reply: Arc<Mutex<(u16, Value)>>,
}

impl Server {
    fn start(status: u16, body: Value) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (asked, reply) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new((status, body))));
        let (count, answer) = (asked.clone(), reply.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let is_me = line.starts_with("GET /api/desktop/me ");
                let mut stale = false;
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    stale |= line.contains(STALE);
                    line.clear();
                }
                if is_me { count.fetch_add(1, Ordering::SeqCst); }
                let (status, body) = if stale { (401, json!({"error": "invalid_token"})) } else { answer.lock().unwrap().clone() };
                let text = body.to_string();
                let _ = write!(reader.into_inner(), "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, text.len(), text);
            }
        });
        Server { address, asked, reply }
    }

    fn says(&self, status: u16, body: Value) {
        *self.reply.lock().unwrap() = (status, body);
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

struct Person {
    dir: PathBuf,
    site: String,
}

impl Person {
    fn new(name: &str, site: &str) -> Person {
        let dir = std::env::temp_dir().join(format!("penelope-account-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        Person { dir, site: site.to_string() }
    }

    fn command(&self, token: Option<&str>, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_penelope"));
        cmd.args(args).current_dir(&self.dir).stdin(Stdio::null())
            .env("PENELOPE_RELEASE_GATE", "1").env("LAERTES_SITE", &self.site)
            .env("HOME", self.dir.join("home")).env("USERPROFILE", self.dir.join("home"))
            .env("PENELOPE_HOME", self.dir.join("home/.penelope")).env("PENELOPE_CLOUD_FILE", self.dir.join("home/cloud.json"))
            .env("LC_ALL", "C")
            .env_remove("LAERTES_API_KEY").env_remove("LAERTES_API").env_remove("DBUS_SESSION_BUS_ADDRESS");
        if let Some(t) = token { cmd.env("LAERTES_API_KEY", t); }
        cmd
    }

    fn run(&self, token: Option<&str>, args: &[&str]) -> (Option<i32>, String, String) {
        let out = self.command(token, args).output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
    }

    fn saved(&self) -> Value {
        let text = std::fs::read_to_string(self.dir.join("home/.penelope/config.json")).unwrap_or_default();
        serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)["onboarding"].clone()
    }

    fn save(&self, onboarding: Value) {
        std::fs::create_dir_all(self.dir.join("home/.penelope")).unwrap();
        std::fs::write(self.dir.join("home/.penelope/config.json"), json!({"onboarding": onboarding}).to_string()).unwrap();
    }
}

impl Drop for Person {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn account(state: &str) -> Value {
    json!({"email": "person@example.test", "plan": {"slug": "free", "name": "Free"}, "access": {"state": state}})
}

const USES: &[&[&str]] = &[
    &["chat"], &["ask", "hi"], &["init"], &["setup"], &["agents"], &["cluster", "run", "goal"], &["factory", "list"], &["mcp"], &["serve"],
    &["acp"], &["tool", "call", "read_file", "{}"], &["sessions"], &["no-such-command"],
];

#[test]
fn nothing_runs_without_an_account_and_the_ways_to_one_stay_open() {
    let server = Server::start(200, account("open"));
    let person = Person::new("none", &server.address);
    // "skipped" is the old way in without an account.
    for old in [Value::Null, json!({"account": "skipped"}), json!({"account": "connected", "access": "locked"})] {
        person.save(old.clone());
        for args in USES {
            let (code, out, err) = person.run(None, args);
            assert!(code == Some(1) && err.contains("penelope login laertes"), "{old} {args:?}: {code:?} {out} {err}");
        }
    }
    assert!(!person.dir.join(".penelope").exists(), "init made no project folder");
    // An API key pays for requests. It is no sign-in.
    let (code, _, err) = person.run(Some("lae_abcdefghijABCDEFGHIJ0123456789klmnopqrst"), &["sessions"]);
    assert!(code == Some(1) && err.contains("penelope login laertes"), "{err}");
    assert_eq!(server.asked(), 0);
    for args in [&["--version"][..], &["--help"], &["auth"], &["doctor"], &["chat", "--help"]] {
        let (_, out, err) = person.run(None, args);
        assert!(!out.is_empty() && !err.contains("penelope login laertes"), "{args:?}: {out} {err}");
    }
}

#[test]
fn a_locked_account_waits_for_the_release_and_an_open_one_also_starts_offline() {
    let server = Server::start(200, account("locked"));
    let person = Person::new("locked", &server.address);
    for args in USES {
        let (code, _, err) = person.run(Some(TOKEN), args);
        assert!(code == Some(1) && err.contains("locked until the first release"), "{args:?}: {code:?} {err}");
    }
    assert_eq!(person.saved()["access"], "locked");
    assert_eq!(server.asked(), USES.len(), "a locked account asks again at every start");

    server.says(200, account("open"));
    let (code, _, err) = person.run(Some(TOKEN), &["sessions"]);
    assert_eq!(code, Some(0), "{err}");
    let saved = person.saved();
    assert_eq!((saved["account"].as_str(), saved["access"].as_str(), saved["email"].as_str()), (Some("connected"), Some("open"), Some("person@example.test")));
    assert!(!std::fs::read_to_string(person.dir.join("home/.penelope/config.json")).unwrap().contains("pen_desk_"));

    // The stored answer counts from here on: no question, no network, and a factory timer needs no token of its own.
    let before = server.asked();
    let offline = Person { dir: person.dir.clone(), site: "http://127.0.0.1:1".to_string() };
    assert_eq!(offline.run(None, &["sessions"]).0, Some(0));
    assert_eq!(server.asked(), before);
    std::mem::forget(offline);
}

#[test]
fn a_session_the_server_ended_or_cannot_confirm_does_not_open_penelope() {
    let server = Server::start(503, json!({}));
    let person = Person::new("ended", &server.address);
    let (code, _, err) = person.run(Some(TOKEN), &["sessions"]);
    assert!(code == Some(1) && err.contains("did not answer") && err.contains("503"), "{err}");
    assert_eq!(person.saved(), Value::Null, "no answer changes nothing");
    server.says(401, json!({"error": "invalid_token"}));
    let (code, _, err) = person.run(Some(TOKEN), &["sessions"]);
    assert!(code == Some(1) && err.contains("penelope login laertes"), "{err}");

    // An open terminal session that ended on the website: this start still runs, the next one asks for the sign-in.
    person.save(json!({"account": "connected", "access": "open", "by": "cli", "email": "person@example.test"}));
    assert_eq!(person.run(Some(TOKEN), &["sessions"]).0, Some(0), "only an interactive start asks again");
    let mut chat = person.command(Some(TOKEN), &["chat", "--plain"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let start = Instant::now();
    while person.saved()["account"] != "" && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(chat.stdin.take());
    let _ = chat.wait();
    assert_eq!(person.saved()["account"], "", "the chat asked behind its start");
    let (code, _, err) = person.run(Some(TOKEN), &["sessions"]);
    assert!(code == Some(1) && err.contains("penelope login laertes"), "{err}");
}

#[test]
fn an_old_token_hides_no_newer_sign_in_and_ends_no_sign_in_of_the_desktop() {
    let server = Server::start(200, account("open"));
    let person = Person::new("stale", &server.address);
    // The desktop app signed in here and waits for the release. Its own token is in the keychain, unknown to this program.
    let desktop = json!({"account": "connected", "access": "locked", "email": "person@example.test", "done": true});
    person.save(desktop.clone());
    let (code, _, err) = person.run(Some(STALE), &["sessions"]);
    assert!(code == Some(1) && err.contains("penelope login laertes"), "{err}");
    assert_eq!(person.saved(), desktop);

    // A forgotten variable of the shell, and a sign-in after it in the key file.
    std::fs::write(person.dir.join("home/cloud.json"), json!({"key": TOKEN}).to_string()).unwrap();
    let (code, _, err) = person.run(Some(STALE), &["sessions"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(person.saved()["access"], "open");
}
