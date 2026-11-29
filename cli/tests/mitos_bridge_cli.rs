//! End-to-end proof for Mitos Bridge: the real `penelope mitos bridge` process in front of a fake MCP server.
//! Plain mode over stdin and stdout, shared mode over the socket with `status` and `connect`, and the usage errors.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

/// A small MCP server: `echo` (read only) and `append` (a write). It records its own command line in STATE.argv.
const FAKE: &str = r#"
import sys, json
state = sys.argv[1]
open(state + ".argv", "w").write(json.dumps(sys.argv[2:]))
def out(m):
    sys.stdout.write(json.dumps(m) + "\n")
    sys.stdout.flush()
TOOLS = [
    {"name": "echo", "description": "Echo one text. It answers with the same text.", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}, "annotations": {"readOnlyHint": True}},
    {"name": "append", "description": "Append a line to the state file.", "inputSchema": {"type": "object", "properties": {"line": {"type": "string"}}}},
]
for raw in sys.stdin:
    m = json.loads(raw)
    if "id" not in m:
        continue
    p = m.get("params", {})
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake"}}
    elif m["method"] == "tools/list":
        r = {"tools": TOOLS}
    elif m["method"] == "tools/call":
        a = p.get("arguments", {})
        if p["name"] == "append":
            with open(state, "a") as f:
                f.write(a["line"] + "\n")
            r = {"content": [{"type": "text", "text": "appended"}], "isError": False}
        else:
            r = {"content": [{"type": "text", "text": "echo:" + a.get("text", "")}], "isError": False}
    else:
        r = {}
    out({"jsonrpc": "2.0", "id": m["id"], "result": r})
"#;

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-mitos-bridge-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let d = d.canonicalize().unwrap();
    std::fs::write(d.join("fake.py"), FAKE).unwrap();
    d
}

fn penelope(cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_penelope"));
    cmd.args(["--root", cwd.join(".penelope").to_str().unwrap()]).current_dir(cwd);
    cmd
}

fn child_args(cwd: &Path) -> Vec<String> {
    vec![PYTHON.to_string(), cwd.join("fake.py").display().to_string(), cwd.join("state.txt").display().to_string(), "--root".to_string(), "kept".to_string()]
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn mitos_init(id: u64) -> Value {
    request(id, "initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {"experimental": {"laertes/mitos": {"version": 0, "features": ["index", "describe"]}}}}))
}

#[test]
fn the_plain_bridge_speaks_mitos_and_finishes_a_batch_after_its_client_leaves() {
    let cwd = temp("plain");
    let jobs = cwd.join("jobs");
    let mut child = penelope(&cwd)
        .args(["mitos", "bridge", "--jobs", jobs.to_str().unwrap(), "--"]).args(child_args(&cwd))
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        for line in [mitos_init(1), request(2, "tools/list", json!({})), request(3, "tools/call", json!({"name": "echo", "arguments": {"text": "hi"}})),
                     request(4, "mitos/batch", json!({"calls": [{"name": "append", "arguments": {"line": "one"}}, {"name": "append", "arguments": {"line": "two"}}]}))] {
            writeln!(stdin, "{}", line).unwrap();
        }
    }
    // The client is gone; the bridge still runs the job to its end before it exits.
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let answers: Vec<Value> = String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let by_id = |id: u64| answers.iter().find(|a| a["id"] == json!(id)).unwrap().clone();
    assert_eq!(by_id(1)["result"]["capabilities"]["experimental"]["laertes/mitos"]["version"], 2);
    assert_eq!(by_id(2)["result"]["tools"][0]["inputSchema"], json!({"type": "object"}), "the index");
    assert_eq!(by_id(2)["result"]["_meta"]["laertes/mitos"]["listHash"].as_str().unwrap().len(), 64);
    assert_eq!(by_id(3)["result"]["content"][0]["text"], "echo:hi");
    assert_eq!(by_id(3)["result"]["_meta"]["laertes/mitos"]["l"], 0);
    let id = by_id(4)["result"]["id"].as_str().unwrap().to_string();
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(jobs.join(format!("{}.json", id))).unwrap()).unwrap();
    assert_eq!(doc["state"], "done");
    // The fake child writes with the platform line ending; Windows gives \r\n.
    assert_eq!(std::fs::read_to_string(cwd.join("state.txt")).unwrap().replace("\r\n", "\n"), "one\ntwo\n");
    let argv: Value = serde_json::from_str(&std::fs::read_to_string(cwd.join("state.txt.argv")).unwrap()).unwrap();
    assert_eq!(argv, json!(["--root", "kept"]), "the flags of the server are the server's own");
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.exists() {
        assert!(Instant::now() < deadline, "{} never appeared", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Stop(Child);

impl Drop for Stop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_shared_bridge_serves_status_and_a_connect_shim() {
    let cwd = temp("shared");
    let bridge = penelope(&cwd)
        .args(["mitos", "bridge", "--shared", "cli", "--pool", "2", "--"]).args(child_args(&cwd))
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let _bridge = Stop(bridge);
    let endpoint = cwd.join(".penelope").join("mitos").join("cli");
    wait_for(&endpoint.join("info.json"));
    // Several tries: the file can appear a moment before the first connection is served.
    let mut status = String::new();
    for _ in 0..50 {
        let out = penelope(&cwd).args(["mitos", "status", "cli"]).output().unwrap();
        if out.status.success() {
            status = String::from_utf8(out.stdout).unwrap();
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(status.contains("pool: 2") && status.contains("revision: 0") && status.contains("queue: 0"), "{}", status);
    // A client that starts commands uses the shim.
    let mut shim = penelope(&cwd).args(["mitos", "connect", "cli"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    {
        let stdin = shim.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", mitos_init(1)).unwrap();
        writeln!(stdin, "{}", request(2, "tools/call", json!({"name": "append", "arguments": {"line": "via shim"}}))).unwrap();
    }
    let mut reader = BufReader::new(shim.stdout.take().unwrap());
    let mut last = Value::Null;
    for _ in 0..2 {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        last = serde_json::from_str(&line).unwrap();
    }
    assert_eq!(last["result"]["_meta"]["laertes/mitos"]["revision"], 1);
    drop(shim.stdin.take());
    let _ = shim.wait();
    let status = String::from_utf8(penelope(&cwd).args(["mitos", "status", "cli"]).output().unwrap().stdout).unwrap();
    assert!(status.contains("revision: 1"), "{}", status);
    assert_eq!(std::fs::read_to_string(cwd.join("state.txt")).unwrap().replace("\r\n", "\n"), "via shim\n");
}

#[test]
fn a_bad_command_line_exits_with_2_and_writes_nothing_to_stdout() {
    let cwd = temp("usage");
    for args in [vec!["mitos"], vec!["mitos", "bridge"], vec!["mitos", "bridge", "--pool", "0", "--", "x"], vec!["mitos", "status", "nobody-serves-this"], vec!["mitos", "bridge", "--", "no-such-program-here"]] {
        let out = penelope(&cwd).args(&args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{:?}", args);
        assert!(out.stdout.is_empty(), "{:?}: {}", args, String::from_utf8_lossy(&out.stdout));
        assert!(!out.stderr.is_empty(), "{:?}", args);
    }
}

/// A SIGTERM or SIGINT ends a shared bridge the clean way: its endpoint files are gone and its child has left.
#[cfg(unix)]
#[test]
fn a_signal_removes_the_endpoint_of_a_shared_bridge() {
    for signal in ["TERM", "INT"] {
        let cwd = temp(&format!("signal-{}", signal));
        let mut bridge = penelope(&cwd)
            .args(["mitos", "bridge", "--shared", "sig", "--"]).args(child_args(&cwd))
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let endpoint = cwd.join(".penelope").join("mitos").join("sig");
        wait_for(&endpoint.join("info.json"));
        let info: Value = serde_json::from_str(&std::fs::read_to_string(endpoint.join("info.json")).unwrap()).unwrap();
        let socket = PathBuf::from(info["path"].as_str().unwrap());
        assert!(socket.exists());
        // Wait until the bridge answers, so its signal handler is installed.
        for _ in 0..100 {
            if penelope(&cwd).args(["mitos", "status", "sig"]).output().unwrap().status.success() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let sent = Command::new("kill").args([&format!("-{}", signal), &bridge.id().to_string()]).status().unwrap();
        assert!(sent.success());
        let deadline = Instant::now() + Duration::from_secs(15);
        let code = loop {
            if let Some(status) = bridge.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "the bridge did not leave after SIG{}", signal);
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(code.success(), "{:?}", code);
        assert!(!endpoint.join("info.json").exists(), "info.json is removed");
        assert!(!socket.exists(), "the socket is removed");
    }
}
