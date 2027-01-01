//! Tests of the MCP sign-in against a fake authorization server and a fake MCP server on localhost. The browser is a
//! thread that follows the authorization URL, so no test opens a real one and none leaves the machine.

use super::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::sync::Arc;

#[derive(Default)]
struct FakeState {
    wrong_state: bool,
    wrong_iss: Option<String>,
    announce_iss: bool,
    refuse_refresh: bool,
    no_resource_metadata: bool,
    /// The PKCE methods the metadata announces; None leaves the field out.
    pkce: Option<Vec<String>>,
    /// The `resource` of the resource metadata: None is the server itself, Some(None) leaves the field out.
    resource_override: Option<Option<String>>,
    /// The authorization server the resource metadata names, when it is not this server.
    as_url: Option<String>,
    /// An answer of the token endpoint to a refresh request: status and error code.
    refresh_status: Option<(u16, String)>,
    metadata_requests: u32,
    expires_in: u64,
    registered: Vec<Value>,
    authorize: Vec<Vec<(String, String)>>,
    token_calls: Vec<Vec<(String, String)>>,
    mcp_auth: Vec<String>,
    codes: HashMap<String, (String, String)>,
    valid_access: Vec<String>,
    valid_refresh: Vec<String>,
    counter: u32,
}

struct Fake {
    base: String,
    state: Arc<Mutex<FakeState>>,
}

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: HashMap<String, String>,
    body: String,
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let mut parts = first.split_whitespace();
    let (method, target) = (parts.next()?.to_string(), parts.next()?.to_string());
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 || line.trim().is_empty() { break; }
        if let Some((k, v)) = line.split_once(':') { headers.insert(k.trim().to_lowercase(), v.trim().to_string()); }
    }
    let length: usize = headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).ok()?;
    let (path, query) = target.split_once('?').map(|(p, q)| (p.to_string(), parse_query(q))).unwrap_or((target.clone(), Vec::new()));
    Some(Request { method, path, query, headers, body: String::from_utf8_lossy(&body).to_string() })
}

fn reply(stream: &mut TcpStream, status: &str, extra: &str, body: &str) {
    let _ = write!(stream, "HTTP/1.1 {}\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, extra, body.len(), body);
}

fn get<'a>(pairs: &'a [(String, String)], key: &str) -> &'a str {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).unwrap_or("")
}

impl Fake {
    fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(FakeState { expires_in: 3600, pkce: Some(vec!["S256".to_string()]), ..Default::default() }));
        let (shared, address) = (state.clone(), base.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let (shared, base) = (shared.clone(), address.clone());
                std::thread::spawn(move || {
                    let mut stream = stream;
                    if let Some(request) = read_request(&stream) { handle(&mut stream, &request, &shared, &base); }
                });
            }
        });
        Fake { base, state }
    }

    fn url(&self) -> String {
        format!("{}/mcp", self.base)
    }

    fn with<T>(&self, f: impl FnOnce(&mut FakeState) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }
}

fn issue(state: &mut FakeState) -> Value {
    state.counter += 1;
    let (access, refresh) = (format!("access-token-{}-zzqx81", state.counter), format!("refresh-token-{}-kkw302", state.counter));
    state.valid_access.push(access.clone());
    state.valid_refresh.push(refresh.clone());
    json!({"access_token": access, "refresh_token": refresh, "token_type": "Bearer", "expires_in": state.expires_in, "scope": "read write"})
}

fn handle(stream: &mut TcpStream, r: &Request, shared: &Arc<Mutex<FakeState>>, base: &str) {
    let mut st = shared.lock().unwrap();
    match (r.method.as_str(), r.path.as_str()) {
        ("POST", "/mcp") => {
            let auth = r.headers.get("authorization").cloned().unwrap_or_default();
            st.mcp_auth.push(auth.clone());
            let ok = auth.strip_prefix("Bearer ").map(|t| st.valid_access.iter().any(|a| a == t)).unwrap_or(false);
            if !ok {
                let challenge = format!("WWW-Authenticate: Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"read write\"\r\n", base);
                return reply(stream, "401 Unauthorized", &challenge, "{}");
            }
            let message: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
            let id = message["id"].clone();
            match message["method"].as_str().unwrap_or("") {
                "initialize" => reply(stream, "200 OK", "Mcp-Session-Id: s1\r\n", &json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake"}}}).to_string()),
                "notifications/initialized" => reply(stream, "202 Accepted", "", ""),
                "tools/list" => reply(stream, "200 OK", "", &json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "ping", "description": "Answers pong", "inputSchema": {"type": "object"}}]}}).to_string()),
                "tools/call" => reply(stream, "200 OK", "", &json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": "pong"}], "isError": false}}).to_string()),
                _ => reply(stream, "200 OK", "", &json!({"jsonrpc": "2.0", "id": id, "result": {}}).to_string()),
            }
        }
        ("GET", "/.well-known/oauth-protected-resource/mcp") if !st.no_resource_metadata => reply(stream, "200 OK", "",
            &{
                let mut meta = json!({"authorization_servers": [st.as_url.clone().unwrap_or(base.to_string())], "scopes_supported": ["read"]});
                match &st.resource_override {
                    None => meta["resource"] = json!(format!("{}/mcp", base)),
                    Some(Some(r)) => meta["resource"] = json!(r),
                    Some(None) => {}
                }
                meta.to_string()
            }),
        ("GET", "/.well-known/oauth-authorization-server") => {
            st.metadata_requests += 1;
            let mut meta = json!({"issuer": base, "authorization_endpoint": format!("{}/authorize", base), "token_endpoint": format!("{}/token", base),
                "registration_endpoint": format!("{}/register", base), "token_endpoint_auth_methods_supported": ["none"]});
            if let Some(methods) = &st.pkce { meta["code_challenge_methods_supported"] = json!(methods); }
            if st.announce_iss { meta["authorization_response_iss_parameter_supported"] = json!(true); }
            reply(stream, "200 OK", "", &meta.to_string())
        }
        ("POST", "/register") => {
            let body: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
            st.registered.push(body);
            let id = format!("client-{}", st.registered.len());
            reply(stream, "201 Created", "", &json!({"client_id": id}).to_string())
        }
        ("GET", "/authorize") => {
            st.authorize.push(r.query.clone());
            let redirect = get(&r.query, "redirect_uri").to_string();
            let valid = get(&r.query, "response_type") == "code" && get(&r.query, "code_challenge_method") == "S256"
                && get(&r.query, "resource") == format!("{}/mcp", base) && redirect.starts_with("http://127.0.0.1:") && !get(&r.query, "code_challenge").is_empty();
            if !valid { return reply(stream, "400 Bad Request", "", "{}"); }
            st.counter += 1;
            let code = format!("code-{}", st.counter);
            st.codes.insert(code.clone(), (get(&r.query, "code_challenge").to_string(), redirect.clone()));
            let state = if st.wrong_state { "forged-state".to_string() } else { get(&r.query, "state").to_string() };
            let iss = match &st.wrong_iss { Some(i) => format!("&iss={}", pct(i)), None if st.announce_iss => format!("&iss={}", pct(base)), None => String::new() };
            reply(stream, "302 Found", &format!("Location: {}?code={}&state={}{}\r\n", redirect, code, pct(&state), iss), "")
        }
        ("POST", "/token") => {
            let form = parse_query(&r.body);
            st.token_calls.push(form.clone());
            match get(&form, "grant_type") {
                "authorization_code" => {
                    let Some((challenge, redirect)) = st.codes.remove(get(&form, "code")) else { return reply(stream, "400 Bad Request", "", r#"{"error":"invalid_grant"}"#) };
                    if pkce_challenge(get(&form, "code_verifier")) != challenge || get(&form, "redirect_uri") != redirect || get(&form, "resource") != format!("{}/mcp", base) {
                        return reply(stream, "400 Bad Request", "", r#"{"error":"invalid_grant"}"#);
                    }
                    let tokens = issue(&mut st);
                    reply(stream, "200 OK", "", &tokens.to_string())
                }
                "refresh_token" => {
                    if let Some((status, code)) = st.refresh_status.clone() {
                        let line = match status { 429 => "429 Too Many Requests", 503 => "503 Service Unavailable", 408 => "408 Request Timeout", 500 => "500 Internal Server Error", 401 => "401 Unauthorized", _ => "400 Bad Request" };
                        return reply(stream, line, "", &json!({"error": code}).to_string());
                    }
                    let old = get(&form, "refresh_token").to_string();
                    if st.refuse_refresh || !st.valid_refresh.contains(&old) { return reply(stream, "400 Bad Request", "", r#"{"error":"invalid_grant","error_description":"refresh token revoked"}"#); }
                    st.valid_refresh.retain(|t| *t != old);
                    let tokens = issue(&mut st);
                    reply(stream, "200 OK", "", &tokens.to_string())
                }
                _ => reply(stream, "400 Bad Request", "", r#"{"error":"unsupported_grant_type"}"#),
            }
        }
        _ => reply(stream, "404 Not Found", "", "{}"),
    }
}

/// The browser of the tests: it follows the authorization URL and then its redirect to the loopback listener.
fn browse(url: &str) {
    let agent = crate::net::agent(10);
    let location = match agent.get(url).call() {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r.header("location").map(str::to_string),
        Err(_) => None,
    };
    if let Some(location) = location {
        let _ = agent.get(&location).call();
    }
}

fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("penelope-mcpauth-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A project root whose registry holds one HTTP server with the url of the fake and the given extra fields.
fn setup(tag: &str, name: &str, url: &str, extra: Value) -> (Ctx, PathBuf) {
    let dir = temp(tag);
    let ctx = crate::config::load(&dir.join(".penelope"));
    let mut entry = json!({"type": "http", "url": url, "allow": true});
    for (k, v) in extra.as_object().cloned().unwrap_or_default() { entry[k] = v; }
    std::fs::write(ctx.root.join("mcp.json"), json!({"servers": {name: entry}}).to_string()).unwrap();
    (ctx, dir)
}

fn run_login(ctx: &Ctx, name: &str, options: &LoginOptions, store: &Store) -> (Result<String, String>, Vec<String>) {
    let lines = Mutex::new(Vec::new());
    let result = login_with(ctx, name, options, &LoginIo {
        open: &|url| { let url = url.to_string(); std::thread::spawn(move || browse(&url)); Ok(()) },
        confirm: &|_| true,
        say: &|line| lines.lock().unwrap().push(line.to_string()),
    }, store);
    (result, lines.into_inner().unwrap())
}

fn short() -> LoginOptions {
    LoginOptions { timeout: Duration::from_secs(20), ..Default::default() }
}

#[test]
fn urls_follow_the_order_of_the_specification() {
    assert_eq!(as_metadata_candidates("https://auth.example.com"), vec![
        "https://auth.example.com/.well-known/oauth-authorization-server", "https://auth.example.com/.well-known/openid-configuration"]);
    assert_eq!(as_metadata_candidates("https://auth.example.com/tenant1"), vec![
        "https://auth.example.com/.well-known/oauth-authorization-server/tenant1",
        "https://auth.example.com/.well-known/openid-configuration/tenant1",
        "https://auth.example.com/tenant1/.well-known/openid-configuration"]);
    assert_eq!(resource_metadata_candidates("https://example.com/public/mcp"), vec![
        "https://example.com/.well-known/oauth-protected-resource/public/mcp", "https://example.com/.well-known/oauth-protected-resource"]);
    assert_eq!(resource_metadata_candidates("https://example.com/"), vec!["https://example.com/.well-known/oauth-protected-resource"]);
    let header = r#"Bearer realm="mcp", resource_metadata="https://x.example/.well-known/oauth-protected-resource", scope="a b""#;
    assert_eq!(challenge_param(header, "resource_metadata").as_deref(), Some("https://x.example/.well-known/oauth-protected-resource"));
    assert_eq!(challenge_param(header, "scope").as_deref(), Some("a b"));
    assert_eq!(challenge_param("Bearer realm=\"mcp\"", "scope"), None);
    assert_eq!(canonical("HTTPS://Mcp.Example.com/mcp/?x=1#f"), "https://mcp.example.com/mcp");
    assert!(secure_url("https://a.example/x") && secure_url("http://127.0.0.1:9/x") && secure_url("http://localhost/x"));
    assert!(!secure_url("http://example.com/x") && !secure_url("https://user:pw@a.example/") && !secure_url("file:///etc/passwd"));
    assert!(resource_matches("https://a.example/mcp", "HTTPS://A.example/mcp/") && !resource_matches("https://a.example/mcp", "https://a.example"));
    assert!(!resource_matches("https://a.example/mcp", "https://b.example/mcp") && !resource_matches("https://a.example/mcpx", "https://a.example/mcp"));
}

#[test]
fn pkce_and_randomness_match_the_known_vectors() {
    // RFC 7636 appendix B.
    assert_eq!(pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    let (a, b) = (random_bytes(32).unwrap(), random_bytes(32).unwrap());
    assert_ne!(a, b);
    assert_eq!(b64url(&a).len(), 43, "32 random bytes make a 43 character verifier");
    assert_eq!(parse_query("a=1%202&b=x+y&c"), vec![("a".into(), "1 2".into()), ("b".into(), "x y".into()), ("c".into(), "".into())]);
    assert_eq!(pct("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
}

#[test]
fn discovery_reads_the_challenge_and_both_metadata_documents() {
    let fake = Fake::start();
    let found = discover(&fake.url()).unwrap();
    assert_eq!(found.resource, fake.url());
    assert_eq!(found.issuer, fake.base);
    assert_eq!(found.authorization_endpoint, format!("{}/authorize", fake.base));
    assert_eq!(found.token_endpoint, format!("{}/token", fake.base));
    assert_eq!(found.registration_endpoint.as_deref(), Some(format!("{}/register", fake.base).as_str()));
    assert_eq!(found.scope.as_deref(), Some("read write"), "the scope of the challenge wins over scopes_supported");
}

#[test]
fn a_server_without_resource_metadata_is_its_own_authorization_server() {
    let fake = Fake::start();
    fake.with(|s| s.no_resource_metadata = true);
    let found = discover(&fake.url()).unwrap();
    assert_eq!(found.issuer, fake.base);
    assert_eq!(found.resource, fake.url());
}

#[test]
fn a_login_registers_a_client_and_exchanges_the_code_with_pkce() {
    let fake = Fake::start();
    let (ctx, dir) = setup("login", "fake-login", &fake.url(), json!({}));
    let store = Store::at(dir.join("home").join("mcp-oauth.json"));
    let (result, lines) = run_login(&ctx, "fake-login", &short(), &store);
    let text = result.unwrap();
    assert!(text.starts_with("signed in: fake-login"), "{}", text);
    let entry = store.get("fake-login").unwrap();
    assert!(entry.access_token.starts_with("access-token-") && entry.refresh_token.as_deref().unwrap().starts_with("refresh-token-"));
    assert_eq!((entry.client_id.as_str(), entry.resource.as_str(), entry.scope.as_deref()), ("client-1", fake.url().as_str(), Some("read write")));
    fake.with(|s| {
        let redirect = s.registered[0]["redirect_uris"][0].as_str().unwrap().to_string();
        assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"), "the redirect is the loopback address: {}", redirect);
        assert_eq!(s.registered[0]["token_endpoint_auth_method"], "none");
        let ask = &s.authorize[0];
        assert_eq!((get(ask, "client_id"), get(ask, "code_challenge_method"), get(ask, "scope")), ("client-1", "S256", "read write"));
        assert!(get(ask, "state").len() >= 40, "the state is 32 random bytes");
        let token = &s.token_calls[0];
        assert_eq!((get(token, "grant_type"), get(token, "redirect_uri")), ("authorization_code", redirect.as_str()));
        assert_eq!(get(token, "resource"), fake.url(), "the resource parameter rides on the token request");
        assert_eq!(pkce_challenge(get(token, "code_verifier")), get(ask, "code_challenge"));
    });
    assert!(lines.iter().any(|l| l.contains("/authorize?") && l.contains("code_challenge=")), "the address is printed: {:?}", lines);
    for output in lines.iter().chain([&text]) {
        assert!(!output.contains(&entry.access_token) && !output.contains(entry.refresh_token.as_deref().unwrap()), "no token in a printed line: {}", output);
    }
    let listing = list_text(&store);
    assert!(listing.contains("fake-login") && listing.contains("signed in, expires in") && listing.contains("refresh token yes"), "{}", listing);
    assert!(!listing.contains(&entry.access_token));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_configured_client_id_skips_the_registration() {
    let fake = Fake::start();
    let (ctx, dir) = setup("static", "fake-static", &fake.url(), json!({"oauth": {"client_id": "my-own-client"}}));
    let store = Store::at(dir.join("mcp-oauth.json"));
    let (result, _) = run_login(&ctx, "fake-static", &short(), &store);
    assert!(result.is_ok(), "{:?}", result);
    fake.with(|s| {
        assert!(s.registered.is_empty());
        assert_eq!(get(&s.authorize[0], "client_id"), "my-own-client");
    });
    assert_eq!(store.get("fake-static").unwrap().client_id, "my-own-client");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bad_state_does_not_end_the_wait_and_nothing_is_stored() {
    let fake = Fake::start();
    fake.with(|s| s.wrong_state = true);
    let (ctx, dir) = setup("state", "fake-state", &fake.url(), json!({}));
    let store = Store::at(dir.join("mcp-oauth.json"));
    // The browser comes back with a forged state. The listener answers 400 and keeps waiting, so the login ends at its
    // timeout and the code never reaches the token endpoint.
    let options = LoginOptions { timeout: Duration::from_millis(1500), ..Default::default() };
    let (result, _) = run_login(&ctx, "fake-state", &options, &store);
    assert!(result.unwrap_err().contains("no answer from the browser"));
    assert!(store.get("fake-state").is_none());
    assert!(fake.with(|s| s.token_calls.is_empty()), "the code is never sent to the token endpoint");
    // The listener itself: a forged state first, a request without one, then the right state ends the wait.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sender = std::thread::spawn(move || {
        let send = |query: &str| {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.write_all(format!("GET /callback?{} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", query, port).as_bytes()).unwrap();
            let mut text = String::new();
            let _ = stream.read_to_string(&mut text);
            text.lines().next().unwrap_or("").to_string()
        };
        (send("code=evil&state=forged"), send("code=evil"), send("code=good&state=right-state"))
    });
    let pairs = wait_for_callback(&listener, port, "right-state", Duration::from_secs(10), None).unwrap();
    assert_eq!(get(&pairs, "code"), "good");
    let (forged, missing, right) = sender.join().unwrap();
    assert!(forged.contains("400") && missing.contains("400") && right.contains("200"), "{} {} {}", forged, missing, right);
    assert!(ct_eq("abc", "abc") && !ct_eq("abc", "abd") && !ct_eq("abc", "abcd"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_wrong_or_missing_issuer_is_refused_before_the_code_is_sent() {
    let fake = Fake::start();
    fake.with(|s| s.wrong_iss = Some("https://evil.example".to_string()));
    let (ctx, dir) = setup("iss", "fake-iss", &fake.url(), json!({}));
    let store = Store::at(dir.join("mcp-oauth.json"));
    let (result, _) = run_login(&ctx, "fake-iss", &short(), &store);
    assert!(result.unwrap_err().contains("another issuer"));
    assert!(fake.with(|s| s.token_calls.is_empty()) && store.get("fake-iss").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_login_without_an_answer_ends_at_the_timeout_and_stores_nothing() {
    let fake = Fake::start();
    let (ctx, dir) = setup("timeout", "fake-timeout", &fake.url(), json!({}));
    let store = Store::at(dir.join("mcp-oauth.json"));
    let lines = Mutex::new(Vec::new());
    let options = LoginOptions { timeout: Duration::from_millis(400), ..Default::default() };
    let result = login_with(&ctx, "fake-timeout", &options, &LoginIo { open: &|_| Ok(()), confirm: &|_| true, say: &|l| lines.lock().unwrap().push(l.to_string()) }, &store);
    assert!(result.unwrap_err().contains("no answer from the browser"));
    assert!(store.get("fake-timeout").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_callback_listener_ignores_other_paths_and_other_hosts() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sender = std::thread::spawn(move || {
        let send = |request: String| {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut text = String::new();
            let _ = stream.read_to_string(&mut text);
            text
        };
        let favicon = send(format!("GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", port));
        let rebinding = send(format!("GET /callback?code=evil&state=x HTTP/1.1\r\nHost: evil.example:{}\r\n\r\n", port));
        let real = send(format!("GET /callback?code=abc&state=xyz HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", port));
        (favicon, rebinding, real)
    });
    let pairs = wait_for_callback(&listener, port, "xyz", Duration::from_secs(10), None).unwrap();
    assert_eq!((get(&pairs, "code"), get(&pairs, "state")), ("abc", "xyz"));
    let (favicon, rebinding, real) = sender.join().unwrap();
    assert!(favicon.starts_with("HTTP/1.1 404") && rebinding.starts_with("HTTP/1.1 400") && real.starts_with("HTTP/1.1 200"));
}

#[test]
fn the_client_names_the_login_command_when_no_sign_in_is_stored() {
    let fake = Fake::start();
    let (ctx, dir) = setup("unsigned", "fake-unsigned", &fake.url(), json!({}));
    let error = crate::mcpclient::probe(&ctx, "fake-unsigned").unwrap_err();
    assert!(error.starts_with("needs sign-in:") && error.contains("penelope mcp login fake-unsigned") && error.contains("/mcp login fake-unsigned"), "{}", error);
    assert!(error.contains("Do not run it and do not open a browser yourself"), "{}", error);
    let rows = crate::plugins::server_rows(&ctx, true);
    let row = rows.iter().find(|r| r.name == "fake-unsigned").unwrap();
    assert_eq!(row.reason, "needs sign-in, run penelope mcp login fake-unsigned");
    assert!(!row.callable && !row.signed_in);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Signs `name` in at the standard store, which a test build keeps apart from the home of the person.
fn sign_in(ctx: &Ctx, name: &str) -> Entry {
    let store = Store::standard();
    let (result, _) = run_login(ctx, name, &short(), &store);
    assert!(result.is_ok(), "{:?}", result);
    store.get(name).unwrap()
}

#[test]
fn a_signed_in_server_is_listed_called_and_counted_as_callable() {
    let fake = Fake::start();
    let (ctx, dir) = setup("signedin", "fake-signedin", &fake.url(), json!({}));
    let entry = sign_in(&ctx, "fake-signedin");
    let tools = crate::mcpclient::probe(&ctx, "fake-signedin").unwrap();
    assert_eq!((tools.len(), tools[0].name.as_str()), (1, "ping"));
    assert_eq!(crate::mcpclient::call(&ctx, "fake-signedin", "ping", &json!({})).unwrap(), "pong");
    assert!(fake.with(|s| s.mcp_auth.iter().filter(|a| **a == format!("Bearer {}", entry.access_token)).count() >= 3), "the bearer rides on every request");
    // The status table counts it, says it is signed in, and `allow --callable` takes it.
    let status = crate::plugins::status(&ctx, true);
    assert!(status.contains("fake-signedin | http") && status.contains("| yes | signed in, ok"), "{}", status);
    assert!(!status.contains(&entry.access_token) && !status.contains(entry.refresh_token.as_deref().unwrap()));
    crate::mcpclient::shutdown_one(&ctx, "fake-signedin");
    let rows = crate::plugins::server_rows(&ctx, true);
    let row = rows.iter().find(|r| r.name == "fake-signedin").unwrap();
    assert!(row.callable && row.signed_in && row.tools == Some(1));
    crate::mcpclient::shutdown_one(&ctx, "fake-signedin");
    let _ = Store::standard().remove("fake-signedin");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_expired_token_is_renewed_before_it_is_sent() {
    let fake = Fake::start();
    let (ctx, dir) = setup("expiry", "fake-expiry", &fake.url(), json!({}));
    let first = sign_in(&ctx, "fake-expiry");
    let store = Store::standard();
    let mut aged = first.clone();
    aged.expires_at = Some(now() - 5);
    store.put("fake-expiry", aged).unwrap();
    crate::mcpclient::shutdown_one(&ctx, "fake-expiry");
    assert_eq!(crate::mcpclient::probe(&ctx, "fake-expiry").unwrap().len(), 1);
    let second = store.get("fake-expiry").unwrap();
    assert_ne!(second.access_token, first.access_token, "a new access token replaced the old one");
    assert_ne!(second.refresh_token, first.refresh_token, "the rotated refresh token is kept");
    fake.with(|s| {
        let refresh = s.token_calls.last().unwrap();
        assert_eq!((get(refresh, "grant_type"), get(refresh, "refresh_token")), ("refresh_token", first.refresh_token.as_deref().unwrap()));
        assert_eq!(get(refresh, "resource"), fake.url());
        assert_eq!(s.mcp_auth.iter().find(|a| !a.is_empty()), Some(&format!("Bearer {}", second.access_token)), "the old token never went out");
    });
    crate::mcpclient::shutdown_one(&ctx, "fake-expiry");
    let _ = store.remove("fake-expiry");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_401_renews_the_token_once_and_sends_the_call_again() {
    let fake = Fake::start();
    let (ctx, dir) = setup("rejected", "fake-rejected", &fake.url(), json!({}));
    let first = sign_in(&ctx, "fake-rejected");
    assert_eq!(crate::mcpclient::probe(&ctx, "fake-rejected").unwrap().len(), 1);
    // The service ends the access token while the process lives.
    fake.with(|s| s.valid_access.clear());
    assert_eq!(crate::mcpclient::call(&ctx, "fake-rejected", "ping", &json!({})).unwrap(), "pong");
    let after = Store::standard().get("fake-rejected").unwrap();
    assert_ne!(after.access_token, first.access_token);
    assert_eq!(fake.with(|s| s.token_calls.iter().filter(|c| get(c, "grant_type") == "refresh_token").count()), 1);
    crate::mcpclient::shutdown_one(&ctx, "fake-rejected");
    let _ = Store::standard().remove("fake-rejected");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_refresh_says_the_sign_in_expired_and_names_the_command() {
    let fake = Fake::start();
    let (ctx, dir) = setup("refused", "fake-refused", &fake.url(), json!({}));
    let first = sign_in(&ctx, "fake-refused");
    fake.with(|s| { s.valid_access.clear(); s.refuse_refresh = true; });
    let error = crate::mcpclient::probe(&ctx, "fake-refused").unwrap_err();
    assert!(error.starts_with("needs sign-in: sign-in expired, run penelope mcp login fake-refused"), "{}", error);
    assert!(!error.contains(&first.access_token) && !error.contains(first.refresh_token.as_deref().unwrap()));
    let kept = Store::standard().get("fake-refused").unwrap();
    assert!(kept.access_token.is_empty() && kept.refresh_token.is_none(), "a refused refresh token is dropped");
    let rows = crate::plugins::server_rows(&ctx, true);
    assert_eq!(rows.iter().find(|r| r.name == "fake-refused").unwrap().reason, "sign-in expired, run penelope mcp login fake-refused");
    let again = crate::mcpclient::probe(&ctx, "fake-refused").unwrap_err();
    assert!(again.contains("sign-in expired"), "{}", again);
    crate::mcpclient::shutdown_one(&ctx, "fake-refused");
    let _ = Store::standard().remove("fake-refused");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_token_goes_only_to_the_url_it_was_issued_for() {
    let fake = Fake::start();
    let (ctx, dir) = setup("bound", "fake-bound", &fake.url(), json!({}));
    sign_in(&ctx, "fake-bound");
    assert!(bearer("fake-bound", &fake.url()).unwrap().is_some());
    assert_eq!(bearer("fake-bound", "https://other.example/mcp").unwrap(), None, "another url gets no token");
    assert!(!signed_in("fake-bound", "https://other.example/mcp"));
    let _ = Store::standard().remove("fake-bound");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_authorization_header_of_the_entry_is_used_as_it_is() {
    let fake = Fake::start();
    let (ctx, dir) = setup("ownauth", "fake-ownauth", &fake.url(), json!({"headers": {"Authorization": "Bearer manual-key"}}));
    let error = crate::mcpclient::probe(&ctx, "fake-ownauth").unwrap_err();
    assert!(error.contains("needs sign-in"), "{}", error);
    assert_eq!(fake.with(|s| s.mcp_auth.clone()), vec!["Bearer manual-key".to_string()]);
    let (result, _) = run_login(&ctx, "fake-ownauth", &short(), &Store::at(dir.join("x.json")));
    assert!(result.unwrap_err().contains("sends its own Authorization header"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_token_file_is_private_and_logout_deletes_the_entry() {
    let dir = temp("file");
    let store = Store::at(dir.join("a").join("mcp-oauth.json"));
    let entry = Entry { resource: "https://a.example/mcp".into(), token_endpoint: "https://a.example/token".into(), client_id: "c".into(),
        access_token: "access-token-file-test-1".into(), refresh_token: Some("refresh-token-file-test-1".into()), ..Default::default() };
    store.put("one", entry.clone()).unwrap();
    store.put("two", entry).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.path()), 0o600);
        // A file that arrived with looser rights is tightened the next time it is read.
        std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(store.names().len(), 2);
        assert_eq!(mode(store.path()), 0o600);
    }
    assert_eq!(store.remove("one"), Ok(true));
    assert_eq!(store.remove("one"), Ok(false));
    assert_eq!(store.names().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_token_file_is_never_written_inside_a_git_work_tree() {
    let dir = temp("git");
    std::fs::create_dir_all(dir.join("repo").join(".git")).unwrap();
    let store = Store::at(dir.join("repo").join("sub").join("mcp-oauth.json"));
    let error = store.put("x", Entry::default()).unwrap_err();
    assert!(error.contains("git work tree"), "{}", error);
    assert!(!store.path().exists());
    // The default place is below the penelope home, which is no project.
    assert!(Store::standard().path().ends_with(FILE_NAME));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_privacy_filter_masks_every_token_the_process_knows() {
    let dir = temp("mask");
    let store = Store::at(dir.join("mcp-oauth.json"));
    let entry = Entry { access_token: "opaque0123456789abcdef".into(), refresh_token: Some("rotating9876543210fedcba".into()), ..Default::default() };
    store.put("masked", entry).unwrap();
    let (masked, hits) = crate::privacy::mask("the server echoed opaque0123456789abcdef and rotating9876543210fedcba back");
    assert_eq!(hits, 2, "{}", masked);
    assert!(!masked.contains("opaque0123456789abcdef") && !masked.contains("rotating9876543210fedcba") && masked.contains("[masked:token]"), "{}", masked);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------- the review of the first version

/// Gives this test thread a token file of its own.
fn own_store(tag: &str) -> (Store, PathBuf) {
    let dir = temp(tag);
    let path = dir.join("home").join("mcp-oauth.json");
    TEST_STORE.with(|p| *p.borrow_mut() = Some(path.clone()));
    (Store::at(path), dir)
}

fn token_entry(access: &str, refresh: &str) -> Entry {
    Entry { resource: "https://a.example/mcp".into(), token_endpoint: "https://a.example/token".into(), client_id: "c".into(),
            access_token: access.into(), refresh_token: Some(refresh.into()), ..Default::default() }
}

#[test]
fn an_attacker_authorization_server_is_refused_unless_confirmed_or_pinned() {
    let resource = Fake::start();
    let attacker = Fake::start();
    resource.with(|s| s.as_url = Some(attacker.base.clone()));
    let (ctx, dir) = setup("mixup", "fake-mixup", &resource.url(), json!({}));
    let store = Store::at(dir.join("mcp-oauth.json"));
    let (prompts, opened) = (Mutex::new(Vec::new()), Mutex::new(0u32));
    let go = |options: &LoginOptions, ctx: &Ctx, answer: bool| login_with(ctx, "fake-mixup", options, &LoginIo {
        open: &|url| { *opened.lock().unwrap() += 1; let url = url.to_string(); std::thread::spawn(move || browse(&url)); Ok(()) },
        confirm: &|prompt| { prompts.lock().unwrap().push(prompt.to_string()); answer },
        say: &|_| {},
    }, &store);
    // The person says no: the prompt names the authorization server and the resource, nothing goes to the attacker.
    let error = go(&short(), &ctx, false).unwrap_err();
    assert!(error.contains("was not confirmed") && error.contains(&format!("--confirm {}", attacker.base)), "{}", error);
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains(&attacker.base) && prompt.contains(&resource.url()), "{}", prompt);
    assert_eq!(*opened.lock().unwrap(), 0, "the browser stays closed");
    attacker.with(|s| assert!(s.registered.is_empty() && s.authorize.is_empty() && s.token_calls.is_empty(), "no request reached the attacker beyond its metadata"));
    // An origin typed with --confirm that is not the issuer does not count.
    let wrong = LoginOptions { confirm_origin: Some("https://elsewhere.example".into()), ..short() };
    assert!(go(&wrong, &ctx, false).unwrap_err().contains("was not confirmed"));
    // A pin in the entry that names another server refuses before any prompt.
    let (pinned_ctx, pinned_dir) = setup("mixup-pin", "fake-mixup", &resource.url(), json!({"oauth": {"issuer": resource.base}}));
    let count = prompts.lock().unwrap().len();
    let error = go(&short(), &pinned_ctx, true).unwrap_err();
    assert!(error.contains("pins") && error.contains(&attacker.base), "{}", error);
    assert_eq!(prompts.lock().unwrap().len(), count, "a pin is answered without a question");
    // The pinned server itself needs no question, and --confirm ORIGIN stands for a yes.
    let honest = Fake::start();
    let (honest_ctx, honest_dir) = setup("mixup-ok", "fake-mixup", &honest.url(), json!({"oauth": {"issuer": honest.base}}));
    assert!(go(&short(), &honest_ctx, false).is_ok());
    assert_eq!(prompts.lock().unwrap().len(), count, "no question for a pinned server");
    let (typed_ctx, typed_dir) = setup("mixup-typed", "fake-mixup", &honest.url(), json!({}));
    let typed = LoginOptions { confirm_origin: Some(honest.base.clone()), ..short() };
    assert!(go(&typed, &typed_ctx, false).is_ok());
    for d in [dir, pinned_dir, honest_dir, typed_dir] { let _ = std::fs::remove_dir_all(d); }
}

#[test]
fn an_answer_without_iss_needs_a_pinned_or_confirmed_server() {
    let found = Found { resource: "https://a.example/mcp".into(), issuer: "https://as.example".into(), authorization_endpoint: String::new(), token_endpoint: String::new(),
                        registration_endpoint: None, scope: None, iss_parameter_supported: false, auth_methods: vec![] };
    let pairs = |iss: Option<&str>| { let mut v = vec![("state".to_string(), "s".to_string()), ("code".to_string(), "c".to_string())]; if let Some(i) = iss { v.push(("iss".to_string(), i.to_string())); } v };
    assert!(check_response(&pairs(None), "s", &found, false).unwrap_err().contains("neither pinned"));
    assert!(check_response(&pairs(None), "s", &found, true).is_ok());
    assert!(check_response(&pairs(Some("https://as.example")), "s", &found, false).is_ok());
    assert!(check_response(&pairs(Some("https://evil.example")), "s", &found, true).unwrap_err().contains("another issuer"));
    assert!(check_response(&pairs(None), "other", &found, true).unwrap_err().contains("another state"));
}

#[test]
fn a_remote_server_cannot_send_the_client_to_http_or_to_this_machine() {
    assert!(endpoint_ok("https://auth.example.com/token", false));
    for url in ["http://auth.example.com/token", "http://127.0.0.1:8080/token", "http://localhost/x", "http://[::1]/x", "https://127.0.0.1/token", "https://localhost/x"] {
        assert!(!endpoint_ok(url, false), "{} must be refused for a remote server", url);
    }
    assert!(endpoint_ok("http://127.0.0.1:8080/token", true) && !endpoint_ok("http://evil.example/token", true));
    assert!(loopback_server("http://127.0.0.1:9/mcp") && !loopback_server("https://mcp.example.com/mcp") && !loopback_server("https://127.0.0.1.evil.example/mcp"));
    // A remote server names a metadata address and a token endpoint on this machine: no request is made.
    let victim = TcpListener::bind("127.0.0.1:0").unwrap();
    victim.set_nonblocking(true).unwrap();
    let target = format!("http://{}/internal", victim.local_addr().unwrap());
    assert!(get_json(&target, false).unwrap_err().contains("not an address this server may name"));
    let client = Client { id: "c".into(), secret: None, method: "none".into() };
    assert!(matches!(token_call(&target, &client, vec![], false), Err(Failure::Other(text)) if text.contains("not an address")));
    assert!(victim.accept().is_err(), "nothing connected to the service on this machine");
}

#[test]
fn the_token_file_is_closed_to_every_file_tool_and_the_shell() {
    let (store, dir) = own_store("closed");
    store.put("guarded", token_entry("tokfile-secret-aaaa1111", "tokfile-refresh-bbbb2222")).unwrap();
    std::fs::write(store.path().with_file_name("other.txt"), "plain text").unwrap();
    let ctx = crate::config::load(&dir.join(".penelope"));
    let path = store.path().to_string_lossy().to_string();
    let home = store.path().parent().unwrap().to_string_lossy().to_string();
    for (tool, args) in [("read", json!({"path": path})), ("outline", json!({"path": path})), ("write", json!({"path": path, "text": "x"})),
                         ("run", json!({"command": format!("cat {}", path)})), ("run", json!({"command": "cat ~/.penelope/mcp-*"})),
                         ("run", json!({"command": "cd ~/.penelope && cat mcp-oauth.json"})), ("run", json!({"command": "cat ~/.penelope/*oauth*"})),
                         ("read", json!({"path": store.path().with_file_name(".mcp-oauth.json.tmp-1-2").to_string_lossy()}))] {
        let error = crate::mcp::call_raw(&ctx, tool, &args).unwrap_err();
        assert!(error.contains("MCP sign-in tokens") && !error.contains("tokfile-secret"), "{} {}: {}", tool, args, error);
    }
    assert!(crate::files::read(&ctx, &path, 0, 0, "").starts_with("NOT read"));
    assert!(crate::files::read_plain(store.path(), 1 << 20).is_err());
    // A directory search, a listing and a tree never show it, and a search for its words finds nothing.
    let found = crate::files::grep(&ctx, "tokfile-secret", &home, "", false, "");
    assert!(!found.contains("tokfile-secret-aaaa1111") && !found.contains("mcp-oauth"), "{}", found);
    let listed = crate::files::find("*", &home, "");
    assert!(listed.contains("other.txt") && !listed.contains("mcp-oauth"), "{}", listed);
    let tree = crate::files::tree(&home, 2, "");
    assert!(tree.contains("other.txt") && !tree.contains("mcp-oauth"), "{}", tree);
    #[cfg(unix)]
    {
        let link = store.path().with_file_name("innocent.json");
        std::os::unix::fs::symlink(store.path(), &link).unwrap();
        assert!(crate::files::read(&ctx, &link.to_string_lossy(), 0, 0, "").starts_with("NOT read"), "a link to the file is closed too");
        assert!(!crate::files::find("*", &home, "").contains("innocent.json"));
    }
    // Content about the sign-in is no path: a file may be written and searched for the word.
    assert!(protected_call("write", &json!({"path": "notes.md", "text": "the file mcp-oauth.json holds tokens"})).is_none());
    assert!(protected_call("run", &json!({"command": "cargo test --workspace"})).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_token_written_by_another_process_is_masked_after_the_file_changes() {
    let (store, dir) = own_store("reread");
    assert_eq!(mask_known("nothing here").1, 0);
    // A second Penelope writes the file without this process knowing: no put() of this process.
    let mut file = StoreFile { version: 1, ..Default::default() };
    file.servers.insert("foreign".to_string(), token_entry("foreign-token-9f8e7d6c5b4a", "foreign-refresh-1a2b3c4d5e6f"));
    std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
    std::fs::write(store.path(), serde_json::to_string(&file).unwrap()).unwrap();
    let (masked, hits) = mask_known("echo foreign-token-9f8e7d6c5b4a and foreign-refresh-1a2b3c4d5e6f");
    assert_eq!(hits, 2, "{}", masked);
    assert!(!masked.contains("foreign-token-9f8e7d6c5b4a"));
    // A longer file written again is read again.
    file.servers.insert("later".to_string(), token_entry("later-token-0a1b2c3d4e5f", "later-refresh-5f4e3d2c1b0a"));
    std::fs::write(store.path(), serde_json::to_string_pretty(&file).unwrap()).unwrap();
    assert_eq!(mask_known("later-token-0a1b2c3d4e5f").1, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tokens_are_masked_even_with_the_privacy_filter_off() {
    let (store, dir) = own_store("privacy-off");
    store.put("quiet", token_entry("opaque-off-0123456789ab", "opaque-off-refresh-ba9876543210")).unwrap();
    let mut ctx = crate::config::load(&dir.join(".penelope"));
    ctx.cfg["privacy"] = json!("off");
    ctx.cfg["privacy_answers"] = json!(false);
    let said = crate::tools::guard(&ctx, "tool output: opaque-off-0123456789ab");
    assert!(!said.contains("opaque-off-0123456789ab") && said.contains("[masked:token]"), "{}", said);
    let answer = crate::tools::guard_answer(&ctx, "the reply repeats opaque-off-refresh-ba9876543210").0;
    assert!(!answer.contains("opaque-off-refresh") && answer.contains("[masked:token]"), "{}", answer);
    // A token split across two pieces of a stream is held back and masked whole.
    let mut stream = crate::streammask::StreamMask::default();
    let mut out = String::new();
    for piece in ["the token opaque-off-01", "23456789ab ends here\n"] {
        out.push_str(&stream.push(&ctx, piece).unwrap_or_default());
    }
    out.push_str(&stream.flush(&ctx).unwrap_or_default());
    assert!(!out.contains("opaque-off-0123456789ab") && out.contains("[masked:token]"), "{}", out);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_authorization_server_without_s256_is_refused() {
    let fake = Fake::start();
    fake.with(|s| s.pkce = None);
    let error = discover(&fake.url()).err().unwrap();
    assert!(error.contains("S256"), "{}", error);
    fake.with(|s| s.pkce = Some(vec!["plain".to_string()]));
    assert!(discover(&fake.url()).err().unwrap().contains("S256"));
    // With no resource metadata the origin is its own server, and without S256 it is refused as well.
    fake.with(|s| { s.no_resource_metadata = true; s.pkce = None; });
    assert!(discover(&fake.url()).err().unwrap().contains("S256"));
    fake.with(|s| s.pkce = Some(vec!["S256".to_string()]));
    assert!(discover(&fake.url()).is_ok());
}

#[test]
fn the_resource_of_the_metadata_must_be_the_server_itself() {
    let fake = Fake::start();
    fake.with(|s| s.resource_override = Some(Some("https://other.example/mcp".to_string())));
    assert!(discover(&fake.url()).err().unwrap().contains("do not match"));
    // A parent path is no longer enough.
    fake.with(|s| s.resource_override = Some(Some(fake.base.clone())));
    assert!(discover(&fake.url()).err().unwrap().contains("do not match"));
    // No resource field: refused while the metadata exists.
    fake.with(|s| s.resource_override = Some(None));
    assert!(discover(&fake.url()).err().unwrap().contains("names no resource"));
    // The same server written with other case and a trailing slash is the server.
    fake.with(|s| s.resource_override = Some(Some(format!("{}/mcp/", fake.base.replace("http://", "HTTP://")))));
    assert_eq!(discover(&fake.url()).unwrap().resource, fake.url());
}

#[test]
fn only_an_invalid_grant_deletes_the_refresh_token() {
    let fake = Fake::start();
    let (store, dir) = own_store("grant");
    let (ctx, _) = setup("grant", "fake-grant", &fake.url(), json!({}));
    let first = sign_in(&ctx, "fake-grant");
    for (status, code) in [(503u16, "temporarily_unavailable"), (429, "slow_down"), (408, "timeout"), (400, "temporarily_unavailable"), (500, "invalid_grant")] {
        let mut aged = store.get("fake-grant").unwrap();
        aged.expires_at = Some(now() - 5);
        store.put("fake-grant", aged).unwrap();
        fake.with(|s| s.refresh_status = Some((status, code.to_string())));
        let error = bearer("fake-grant", &fake.url()).unwrap_err();
        assert!(error.contains("could not be renewed now") && error.contains("Try again") && !error.starts_with("needs sign-in"), "{} {}: {}", status, code, error);
        assert_eq!(store.get("fake-grant").unwrap().refresh_token, first.refresh_token, "{} {} keeps the refresh token", status, code);
    }
    fake.with(|s| s.refresh_status = Some((400, "invalid_client".to_string())));
    assert!(bearer("fake-grant", &fake.url()).unwrap_err().starts_with("needs sign-in: sign-in expired"));
    assert!(store.get("fake-grant").unwrap().refresh_token.is_none(), "invalid_client ends the sign-in");
    // invalid_grant on a 401 does too.
    let mut again = first.clone();
    again.expires_at = Some(now() - 5);
    store.put("fake-grant", again).unwrap();
    fake.with(|s| s.refresh_status = Some((401, "invalid_grant".to_string())));
    assert!(bearer("fake-grant", &fake.url()).unwrap_err().contains("sign-in expired"));
    assert!(store.get("fake-grant").unwrap().refresh_token.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_login_page_opens_in_the_pane_of_penelope_desktop_when_it_runs() {
    let state = crate::cursor::test_state("mcpauth-pane");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let kept = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let kept = std::sync::Arc::clone(&kept);
            std::thread::spawn(move || {
                use std::io::{BufRead, BufReader, Write};
                let mut line = String::new();
                let mut w = stream.try_clone().unwrap();
                let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut line);
                let ask: serde_json::Value = serde_json::from_str(&line).unwrap_or(serde_json::Value::Null);
                let out = if ask["token"].as_str() == Some("pane-token") { serde_json::json!({"ok": true, "value": true}) } else { serde_json::json!({"ok": false, "error": "wrong token"}) };
                kept.lock().unwrap().push(ask);
                let _ = w.write_all(out.to_string().as_bytes()).and_then(|_| w.write_all(b"\n"));
            });
        }
    });
    let had = std::env::var_os("PENELOPE_DESKTOP");
    std::env::set_var("PENELOPE_DESKTOP", "1");
    std::fs::write(state.dir.join("pane.json"), serde_json::json!({"port": port, "token": "pane-token", "pid": 1}).to_string()).unwrap();
    open_browser("https://login.example/auth?x=1").unwrap();
    let ask = seen.lock().unwrap().clone();
    assert_eq!((ask[0]["op"].as_str(), ask[0]["token"].as_str(), ask[0]["url"].as_str()), (Some("open"), Some("pane-token"), Some("https://login.example/auth?x=1")));
    // A wrong token is refused by the pane, and the refusal reaches the caller.
    std::fs::write(state.dir.join("pane.json"), serde_json::json!({"port": port, "token": "stale", "pid": 1}).to_string()).unwrap();
    let said = open_browser("https://login.example/auth?x=1").unwrap_err();
    assert!(said.contains("sign-in page was not opened") && said.contains("wrong token"), "{}", said);
    assert!(open_browser("file:///etc/passwd").unwrap_err().contains("only http and https"));
    match had { Some(v) => std::env::set_var("PENELOPE_DESKTOP", v), None => std::env::remove_var("PENELOPE_DESKTOP") };
}

#[test]
fn a_server_url_that_only_starts_like_localhost_is_refused() {
    let dir = temp("prefix");
    let ctx = crate::config::load(&dir.join(".penelope"));
    let reg = json!({"servers": {
        "dns": {"type": "http", "url": "http://localhost.evil.example/mcp", "allow": true},
        "dns2": {"type": "http", "url": "http://127.0.0.1.evil.example/mcp", "allow": true},
        "creds": {"type": "http", "url": "http://127.0.0.1@evil.example/mcp", "allow": true}}});
    std::fs::write(ctx.root.join("mcp.json"), reg.to_string()).unwrap();
    for name in ["dns", "dns2", "creds"] {
        assert!(crate::mcpclient::probe(&ctx, name).unwrap_err().contains("must start with https://"), "{}", name);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_token_folder_is_private_and_server_text_loses_its_escape_codes() {
    let dir = temp("private");
    let store = Store::at(dir.join("new").join("home").join("mcp-oauth.json"));
    store.put("x", token_entry("private-token-00000001", "private-refresh-0000002")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for folder in [store.path().parent().unwrap(), store.path().parent().unwrap().parent().unwrap()] {
            assert_eq!(std::fs::metadata(folder).unwrap().permissions().mode() & 0o777, 0o700, "{}", folder.display());
        }
    }
    assert_eq!(plain("a\u{1b}[31mred\u{7}\r\nb"), "a[31mredb");
    assert!(!said("\u{1b}]0;title\u{7}rm -rf\nok").contains('\u{1b}'));
    // An authorization endpoint with an escape code or a space in it is no address.
    assert!(!secure_url("https://a.example/auth\u{1b}[2J") && !secure_url("https://a.example/a b"));
    let _ = std::fs::remove_dir_all(&dir);
}
