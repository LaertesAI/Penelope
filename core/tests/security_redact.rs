//! Security filter (`POST /redact`): two matches that overlap must leave no rest of a secret in the clear.

use penelope_core::config;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn start(dir: &std::path::Path, port: u16) {
    let ctx = config::load(dir);
    let args = vec!["--bind".to_string(), format!("127.0.0.1:{}", port), "--quiet".to_string()];
    std::thread::spawn(move || {
        let _ = penelope_core::server::run(&ctx, &args);
    });
    for _ in 0..400 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("the server did not start on port {}", port);
}

fn post(port: u16, path: &str, body: &Value) -> Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let text = serde_json::to_string(body).unwrap();
    let request = format!(
        "POST {} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        path,
        text.len(),
        text
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    let body = answer.split("\r\n\r\n").nth(1).unwrap_or("");
    serde_json::from_str(body).unwrap_or_else(|e| panic!("the answer is no JSON ({}): {:?}", e, body))
}

fn server(name: &str) -> (u16, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("penelope-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let port = free_port();
    start(&dir, port);
    (port, dir)
}

/// A token prefix and an address in one run: the token match starts first and ends inside the address.
fn overlapping_secret() -> String {
    format!("{}{}@{}", "xoxb-", "abcdefghijklmnopqrstuv", "example.com")
}

fn marker() -> String {
    format!("{}masked:", "[")
}

#[test]
fn an_overlapping_mask_leaves_no_rest_of_the_secret_in_the_clear() {
    let (port, dir) = server("redact-overlap");
    let answer = post(port, "/redact", &json!({"text": overlapping_secret(), "level": "pii"}));
    let _ = std::fs::remove_dir_all(&dir);
    let masked = answer["text"].as_str().unwrap_or("").to_string();
    assert!(masked.contains(&marker()) || masked.contains("[masked:"), "nothing was masked: {:?}", masked);
    assert!(
        !masked.contains("example.com"),
        "the mask stopped inside the address and left the rest in the clear: {:?}",
        masked
    );
}

#[test]
fn an_unknown_level_is_refused_and_never_means_off() {
    let (port, dir) = server("redact-level");
    let answer = post(port, "/redact", &json!({"text": "hello world", "level": "nonE"}));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(answer.get("error").is_some(), "an unknown level must be an error, got {:?}", answer);
}
