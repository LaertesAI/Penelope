//! Protocol surface of the local server behind the security filter: the refusals a client can reach without a
//! token, and the redaction contract on multi-byte text.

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

fn server(name: &str) -> (u16, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("penelope-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let port = free_port();
    start(&dir, port);
    (port, dir)
}

/// Sends one raw request and returns (status, json body). The body is empty for refusals without JSON.
fn send(port: u16, request: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    let status = answer
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no status line in the answer: {:?}", answer));
    let body = answer.split("\r\n\r\n").nth(1).unwrap_or("");
    let value = serde_json::from_str(body).unwrap_or(Value::Null);
    (status, value)
}

fn post(port: u16, path: &str, body: &Value) -> (u16, Value) {
    let text = serde_json::to_string(body).unwrap();
    let request = format!(
        "POST {} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        path,
        text.len(),
        text
    );
    send(port, &request)
}

#[test]
fn a_chunked_body_is_refused_with_411() {
    let (port, dir) = server("backend-chunked");
    let request = "POST /redact HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    let (status, answer) = send(port, request);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status, 411, "answer: {:?}", answer);
}

#[test]
fn a_body_over_the_limit_is_refused_with_413() {
    let (port, dir) = server("backend-large");
    let request = "POST /redact HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 41943040\r\nConnection: close\r\n\r\n";
    let (status, answer) = send(port, request);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status, 413, "answer: {:?}", answer);
}

#[test]
fn an_unknown_endpoint_is_404() {
    let (port, dir) = server("backend-unknown");
    let (status, answer) = post(port, "/nope", &json!({}));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status, 404, "answer: {:?}", answer);
    assert!(answer.get("error").is_some(), "answer: {:?}", answer);
}

#[test]
fn a_get_on_a_post_endpoint_is_405() {
    let (port, dir) = server("backend-get");
    let request = "GET /redact HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    let (status, answer) = send(port, request);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status, 405, "answer: {:?}", answer);
}

#[test]
fn a_redaction_level_of_off_returns_the_text_unchanged() {
    let (port, dir) = server("backend-off");
    let text = "Grüße von max@example.com";
    let (status, answer) = post(port, "/redact", &json!({"text": text, "level": "off"}));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status, 200, "answer: {:?}", answer);
    assert_eq!(answer["text"], json!(text), "answer: {:?}", answer);
    assert_eq!(answer["masked"], json!(false), "answer: {:?}", answer);
}

#[test]
fn a_multi_byte_text_is_masked_without_a_panic_and_keeps_its_letters() {
    let (port, dir) = server("backend-utf8");
    let text = "Grüße, äöüß 1234567890 max@example.com";
    let (status, answer) = post(port, "/redact", &json!({"text": text, "level": "pii"}));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status, 200, "answer: {:?}", answer);
    let masked = answer["text"].as_str().unwrap_or("");
    assert!(masked.contains("Grüße"), "the letters were lost: {:?}", masked);
    assert!(!masked.contains("max@example.com"), "the address was not masked: {:?}", masked);
}
