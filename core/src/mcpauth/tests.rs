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
        let state = Arc::new(Mutex::new(FakeState { expires_in: 3600, ..Default::default() }));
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
            &json!({"resource": format!("{}/mcp", base), "authorization_servers": [base], "scopes_supported": ["read"]}).to_string()),
        ("GET", "/.well-known/oauth-authorization-server") => {
            let mut meta = json!({"issuer": base, "authorization_endpoint": format!("{}/authorize", base), "token_endpoint": format!("{}/token", base),
                "registration_endpoint": format!("{}/register", base), "code_challenge_methods_supported": ["S256"], "token_endpoint_auth_methods_supported": ["none"]});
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
    assert!(resource_allowed("https://a.example/mcp", "https://a.example") && resource_allowed("https://a.example/mcp", "https://a.example/mcp"));
    assert!(!resource_allowed("https://a.example/mcp", "https://b.example/mcp") && !resource_allowed("https://a.example/mcpx", "https://a.example/mcp"));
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
fn a_state_mismatch_is_refused_and_nothing_is_stored() {
    let fake = Fake::start();
    fake.with(|s| s.wrong_state = true);
    let (ctx, dir) = setup("state", "fake-state", &fake.url(), json!({}));
    let store = Store::at(dir.join("mcp-oauth.json"));
    let (result, _) = run_login(&ctx, "fake-state", &short(), &store);
    let error = result.unwrap_err();
    assert!(error.contains("another state") && error.starts_with("NOT signed in"), "{}", error);
    assert!(store.get("fake-state").is_none());
    assert!(fake.with(|s| s.token_calls.is_empty()), "the code is never sent to the token endpoint");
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
    let result = login_with(&ctx, "fake-timeout", &options, &LoginIo { open: &|_| Ok(()), say: &|l| lines.lock().unwrap().push(l.to_string()) }, &store);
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
    let pairs = wait_for_callback(&listener, port, Duration::from_secs(10), None).unwrap();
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
