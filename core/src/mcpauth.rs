//! Sign-in for MCP servers behind streamable HTTP (the MCP authorization specification, OAuth 2.1).
//!
//! The flow of `penelope mcp login NAME`:
//!
//! 1. Ask the server unauthenticated. A 401 names the protected resource metadata (`WWW-Authenticate: resource_metadata`)
//!    and may name the scope. Without the header the well-known paths are tried, then the origin is the authorization
//!    server (servers older than the 2025-06 revision).
//! 2. Read the authorization server metadata (OAuth first, then OpenID Connect, in the order of the specification).
//!    The `issuer` in the document must equal the issuer that built the URL.
//! 3. Take a client id: the one in the server entry or on the command line, else register one (RFC 7591) with a
//!    loopback redirect on `127.0.0.1` and a random port.
//! 4. Open the browser on the authorization URL (PKCE S256, `resource` of RFC 8707, a random `state`). The URL is also
//!    printed. One request on the loopback listener ends the wait; it ends after five minutes at the latest.
//! 5. Check `state` and `iss`, exchange the code with the verifier, and store the tokens.
//!
//! The tokens live in `~/.penelope/mcp-oauth.json` (`PENELOPE_HOME` moves it) with mode 0600, never in a project, never
//! in `config.json` or `mcp.json`. A token is bound to the url of the server it was issued for and goes to no other
//! host. Tokens are random strings that the key rules of the privacy filter cannot recognise, so every token this
//! process knows is registered here and `privacy::mask` replaces it wherever it shows up.
//!
//! Penelope never reads the OAuth state of the claude command and never uses the Claude subscription token here.
//! Left out: Client ID Metadata Documents (a client has no public HTTPS page to host one) and token revocation at logout.

use crate::config::Ctx;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The login ends after this long without a callback.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
/// A token this close to its end is refreshed before it is sent.
const SKEW_SECS: u64 = 60;
const FILE_NAME: &str = "mcp-oauth.json";

// ---------------------------------------------------------------- random, hashes, encodings

/// Random bytes from the operating system: `/dev/urandom` on Unix, `BCryptGenRandom` on Windows.
pub fn random_bytes(count: usize) -> Result<Vec<u8>, String> {
    let mut buffer = vec![0u8; count];
    #[cfg(unix)]
    {
        let mut file = std::fs::File::open("/dev/urandom").map_err(|e| format!("no system randomness: {}", e))?;
        file.read_exact(&mut buffer).map_err(|e| format!("no system randomness: {}", e))?;
    }
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(algorithm: *mut std::ffi::c_void, buffer: *mut u8, count: u32, flags: u32) -> i32;
        }
        // 0x2 is BCRYPT_USE_SYSTEM_PREFERRED_RNG; a status of 0 is success.
        let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), buffer.as_mut_ptr(), count as u32, 0x2) };
        if status != 0 {
            return Err(format!("no system randomness: BCryptGenRandom answered {}", status));
        }
    }
    Ok(buffer)
}

/// Base64 with the URL alphabet and no padding (RFC 4648 section 5), the form PKCE and `state` use.
pub fn b64url(data: &[u8]) -> String {
    crate::brief::b64_encode(data).trim_end_matches('=').replace('+', "-").replace('/', "_")
}

/// The PKCE challenge of a verifier: `BASE64URL(SHA256(verifier))`.
pub fn pkce_challenge(verifier: &str) -> String {
    b64url(&crate::brief::sha256(verifier.as_bytes()))
}

/// Percent-encodes everything except the unreserved characters of RFC 3986.
pub fn pct(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

fn pct_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        match bytes[i] {
            b'+' => { out.push(b' '); i += 1; }
            b'%' if i + 3 <= bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(b) => { out.push(b); i += 3; }
                    None => { out.push(b'%'); i += 1; }
                }
            }
            b => { out.push(b); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// The pairs of a query string or a form body, decoded.
pub fn parse_query(query: &str) -> Vec<(String, String)> {
    query.split('&').filter(|p| !p.is_empty()).map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (pct_decode(k), pct_decode(v))
    }).collect()
}

/// Encodes query or form key-value pairs using percent-encoding.
pub fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", pct(k), pct(v))).collect::<Vec<_>>().join("&")
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ---------------------------------------------------------------- urls

/// (scheme, authority, path with query) of an absolute URL. The fragment is dropped.
fn split_url(url: &str) -> Option<(String, String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let rest = rest.split('#').next().unwrap_or(rest);
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.is_empty() {
        return None;
    }
    Some((scheme.to_lowercase(), authority.to_lowercase(), tail.to_string()))
}

fn host_of(authority: &str) -> &str {
    if authority.starts_with('[') {
        return authority.split(']').next().map(|h| &authority[..h.len() + 1]).unwrap_or(authority);
    }
    authority.split(':').next().unwrap_or(authority)
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// True for an https URL, or an http URL on the loopback interface (a local server and the tests). A URL with
/// credentials, a control character or a space in it is never accepted. This is the rule for the address of an MCP
/// server itself.
pub fn secure_url(url: &str) -> bool {
    let Some((scheme, authority, _)) = split_url(url) else { return false };
    if authority.contains('@') || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let host = host_of(&authority);
    scheme == "https" || (scheme == "http" && is_loopback(host))
}

/// True when the address of the MCP server is on this machine. Only then may its metadata, authorization, token and
/// registration endpoints use plain http on the loopback interface.
pub fn loopback_server(server_url: &str) -> bool {
    split_url(server_url).map(|(_, authority, _)| is_loopback(host_of(&authority))).unwrap_or(false)
}

/// The rule for every address a server names (metadata, authorization, token, registration). A remote server may name
/// https addresses on other hosts only: plain http and the loopback interface would let it reach services on this
/// machine. A server on the loopback interface (a local server, the tests) may name http addresses on the loopback.
pub fn endpoint_ok(url: &str, local_server: bool) -> bool {
    if !secure_url(url) {
        return false;
    }
    let Some((scheme, authority, _)) = split_url(url) else { return false };
    if local_server { is_loopback(host_of(&authority)) || scheme == "https" } else { scheme == "https" && !is_loopback(host_of(&authority)) }
}

/// The origin of a URL: `https://host:port`.
pub fn origin_of(url: &str) -> Option<String> {
    split_url(url).map(|(s, a, _)| format!("{}://{}", s, a))
}

/// The canonical resource URI of a server (RFC 8707): lower-case scheme and host, no query, no fragment, no trailing slash.
pub fn canonical(url: &str) -> String {
    match split_url(url) {
        Some((s, a, tail)) => {
            let path = tail.split('?').next().unwrap_or("").trim_end_matches('/');
            format!("{}://{}{}", s, a, path)
        }
        None => url.trim().to_string(),
    }
}

/// The metadata URL of RFC 8414 and RFC 9728 with the well-known segment inserted between host and path.
fn well_known(url: &str, suffix: &str) -> Option<String> {
    let (s, a, tail) = split_url(url)?;
    let path = tail.split('?').next().unwrap_or("").trim_end_matches('/');
    Some(format!("{}://{}/.well-known/{}{}", s, a, suffix, path))
}

/// The protected resource metadata URLs to try when the 401 names none: the path of the endpoint first, then the root.
pub fn resource_metadata_candidates(server_url: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(url) = well_known(server_url, "oauth-protected-resource") {
        out.push(url);
    }
    if let Some(origin) = origin_of(server_url) {
        let root = format!("{}/.well-known/oauth-protected-resource", origin);
        if !out.contains(&root) {
            out.push(root);
        }
    }
    out
}

/// The authorization server metadata URLs in the priority order of the specification.
pub fn as_metadata_candidates(issuer: &str) -> Vec<String> {
    let Some((s, a, tail)) = split_url(issuer) else { return Vec::new() };
    let path = tail.split('?').next().unwrap_or("").trim_end_matches('/');
    let base = format!("{}://{}", s, a);
    if path.is_empty() {
        vec![format!("{}/.well-known/oauth-authorization-server", base), format!("{}/.well-known/openid-configuration", base)]
    } else {
        vec![format!("{}/.well-known/oauth-authorization-server{}", base, path),
             format!("{}/.well-known/openid-configuration{}", base, path),
             format!("{}{}/.well-known/openid-configuration", base, path)]
    }
}

/// One parameter of a `WWW-Authenticate` challenge, quoted or bare.
pub fn challenge_param(header: &str, name: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let key = format!("{}=", name.to_lowercase());
    let mut from = 0;
    while let Some(found) = lower[from..].find(&key) {
        let at = from + found;
        let before_ok = at == 0 || matches!(lower.as_bytes()[at - 1], b' ' | b',' | b'\t');
        if before_ok {
            let rest = &header[at + key.len()..];
            if let Some(quoted) = rest.strip_prefix('"') {
                return quoted.split('"').next().map(str::to_string);
            }
            return Some(rest.split([',', ' ']).next().unwrap_or("").to_string());
        }
        from = at + key.len();
    }
    None
}

/// Whether the resource named by the metadata is the server itself, after canonicalisation (RFC 9728 section 3.3).
fn resource_matches(server_url: &str, resource: &str) -> bool {
    canonical(server_url) == canonical(resource)
}

/// Compares two secrets in time that does not depend on where they differ.
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

/// Server-supplied text without control and escape characters, so it cannot move the cursor or recolour the terminal.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

// ---------------------------------------------------------------- the token file

/// What is stored for one server. There is no `Debug` on it: a token must not reach a log by `{:?}`.
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Entry {
    /// The canonical url of the MCP server the tokens were issued for. A token is sent to this url only.
    pub resource: String,
    /// The `resource` parameter that went to the authorization server.
    #[serde(default)]
    pub resource_param: String,
    pub issuer: String,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    /// `none`, `basic` or `post`.
    #[serde(default)]
    pub auth_method: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub signed_in_at: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct StoreFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    servers: BTreeMap<String, Entry>,
}

#[cfg(test)]
thread_local! {
    /// A test that needs a token file of its own (the thread of a test is its own) names it here.
    pub(crate) static TEST_STORE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// The token file. Every change takes a lock in this process and a lock file between processes.
pub struct Store {
    path: PathBuf,
}

fn write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

impl Store {
    pub fn at(path: PathBuf) -> Store {
        Store { path }
    }

    /// `~/.penelope/mcp-oauth.json`, or the file in `PENELOPE_MCP_OAUTH_FILE`. A test build without the variable uses a
    /// folder of its own, so no test touches the home of the person.
    pub fn standard() -> Store {
        #[cfg(test)]
        if let Some(path) = TEST_STORE.with(|p| p.borrow().clone()) {
            return Store::at(path);
        }
        if let Some(path) = std::env::var("PENELOPE_MCP_OAUTH_FILE").ok().filter(|p| !p.trim().is_empty()) {
            return Store::at(PathBuf::from(path));
        }
        #[cfg(test)]
        {
            return Store::at(std::env::temp_dir().join(format!("penelope-mcp-oauth-test-{}", std::process::id())).join(FILE_NAME));
        }
        #[cfg(not(test))]
        Store::at(crate::platform::penelope_home().join(FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> StoreFile {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&self.path) {
                if meta.permissions().mode() & 0o077 != 0 {
                    let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        std::fs::read_to_string(&self.path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    pub fn get(&self, name: &str) -> Option<Entry> {
        self.read().servers.get(name).cloned()
    }

    pub fn names(&self) -> Vec<(String, Entry)> {
        self.read().servers.into_iter().collect()
    }

    /// Reads, lets `change` edit, and writes the file again, under both locks.
    fn update<T>(&self, change: impl FnOnce(&mut BTreeMap<String, Entry>) -> T) -> Result<T, String> {
        refuse_git_tree(&self.path)?;
        let _guard = write_lock().lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        make_private_dir(&dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
        let _file_lock = crate::fslock::Lock::take(&dir, "mcp-oauth.lock")?;
        let mut file = self.read();
        file.version = 1;
        let out = change(&mut file.servers);
        for entry in file.servers.values() {
            register_secrets(entry);
        }
        let text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
        write_private(&self.path, text.as_bytes()).map_err(|e| format!("cannot write {}: {}", self.path.display(), e))?;
        Ok(out)
    }

    pub fn put(&self, name: &str, entry: Entry) -> Result<(), String> {
        self.update(|servers| { servers.insert(name.to_string(), entry); })
    }

    pub fn remove(&self, name: &str) -> Result<bool, String> {
        if !self.path.exists() {
            return Ok(false);
        }
        self.update(|servers| servers.remove(name).is_some())
    }
}

/// Creates the folder of the token file. A folder this call creates gets mode 0700; one that exists keeps its rights.
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    if dir.exists() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Writes through a temporary file that is created with mode 0600, so the bytes are never readable by others, then renames.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{}.tmp-{}-{}", FILE_NAME, std::process::id(), n));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The token file must not sit in a git work tree: a folder with `.git` below the home folder holds a project, and a
/// commit would publish the tokens. The home folder itself may be a repository of dotfiles.
fn refuse_git_tree(path: &Path) -> Result<(), String> {
    let home = crate::platform::home();
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d == home {
            break;
        }
        if d.join(".git").exists() {
            return Err(format!("NOT stored. {} lies inside the git work tree {}. Move PENELOPE_HOME out of it.", path.display(), d.display()));
        }
        dir = d.parent();
    }
    Ok(())
}

// ---------------------------------------------------------------- masking

fn known() -> &'static Mutex<Vec<String>> {
    static KNOWN: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    KNOWN.get_or_init(|| Mutex::new(Vec::new()))
}

/// The size and change time of the token file at the last read for masking.
fn stamp_cell() -> &'static Mutex<Option<(PathBuf, u64, SystemTime)>> {
    static STAMP: OnceLock<Mutex<Option<(PathBuf, u64, SystemTime)>>> = OnceLock::new();
    STAMP.get_or_init(|| Mutex::new(None))
}

/// Reads the token file again when its size or change time differ from the last read. Another process (a second
/// Penelope, a login in another terminal) may have written tokens this process never saw. A token that left the file
/// stays in the list: it was a secret once.
fn refresh_known() {
    let store = Store::standard();
    let now_stamp = std::fs::metadata(store.path()).ok().and_then(|m| m.modified().ok().map(|t| (store.path().to_path_buf(), m.len(), t)));
    let mut last = stamp_cell().lock().unwrap_or_else(|e| e.into_inner());
    if *last == now_stamp && last.is_some() {
        return;
    }
    *last = now_stamp;
    drop(last);
    let mut list = known().lock().unwrap_or_else(|e| e.into_inner());
    for (_, entry) in store.names() {
        collect_secrets(&entry, &mut list);
    }
}

/// True when this process holds a token it must keep out of text, or the token file exists and may hold some.
pub fn has_secrets() -> bool {
    refresh_known();
    Store::standard().names().iter().any(|(_, e)| !e.access_token.is_empty() || e.refresh_token.is_some())
}

fn collect_secrets(entry: &Entry, list: &mut Vec<String>) {
    for secret in [Some(entry.access_token.as_str()), entry.refresh_token.as_deref(), entry.client_secret.as_deref()].into_iter().flatten() {
        if secret.len() >= 8 && !list.iter().any(|s| s == secret) {
            list.push(secret.to_string());
        }
    }
}

fn register_secrets(entry: &Entry) {
    let mut list = known().lock().unwrap_or_else(|e| e.into_inner());
    collect_secrets(entry, &mut list);
}

/// The text with every token this process knows replaced by `[masked:token]`, and the number of replacements.
pub fn mask_known(text: &str) -> (String, usize) {
    refresh_known();
    let list = known().lock().unwrap_or_else(|e| e.into_inner());
    let (mut out, mut hits) = (text.to_string(), 0usize);
    for secret in list.iter() {
        let count = out.matches(secret.as_str()).count();
        if count > 0 {
            out = out.replace(secret.as_str(), "[masked:token]");
            hits += count;
        }
    }
    (out, hits)
}

// ---------------------------------------------------------------- keeping the model away from the file

fn secret_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with("mcp-oauth") || lower.starts_with(".mcp-oauth")
}

/// True for the token file, its temporary files and its lock, and for any link that leads to the token file.
pub fn is_secret_path(path: &Path) -> bool {
    if path.file_name().map(|n| secret_name(&n.to_string_lossy())).unwrap_or(false) {
        return true;
    }
    let standard = Store::standard();
    if path == standard.path() {
        return true;
    }
    match (std::fs::canonicalize(path), std::fs::canonicalize(standard.path())) {
        (Ok(a), Ok(b)) => a == b || a.file_name().map(|n| secret_name(&n.to_string_lossy())).unwrap_or(false),
        _ => false,
    }
}

/// True when a shell command or a path argument names the token file, or a pattern that would match it.
fn names_the_store(text: &str) -> bool {
    let lower = text.to_lowercase();
    const FRAGMENTS: &[&str] = &["mcp-oauth", "mcp-oa", "mcp-o*", "mcp-o?", "mcp-*", "mcp-?", "mcp-[", "oauth.js", "oauth.*", "oauth*", "oauth?"];
    if FRAGMENTS.iter().any(|f| lower.contains(f)) {
        return true;
    }
    let store = Store::standard();
    let full = store.path().to_string_lossy().to_lowercase().replace('\\', "/");
    lower.replace('\\', "/").contains(&full)
}

/// Keys whose value is content, not an address or a command. A file about the sign-in may be written and searched.
const CONTENT_KEYS: &[&str] = &["text", "old", "new", "content", "replacements", "body", "message", "prompt", "query", "question", "note", "summary", "description"];

fn walk_strings(value: &Value, key: &str, hit: &mut bool) {
    match value {
        Value::String(s) if !CONTENT_KEYS.contains(&key) => {
            if names_the_store(s) || (!s.contains('\n') && s.len() < 1024 && is_secret_path(&crate::files::resolve(s, ""))) {
                *hit = true;
            }
        }
        Value::Array(items) => items.iter().for_each(|v| walk_strings(v, key, hit)),
        Value::Object(map) => map.iter().for_each(|(k, v)| walk_strings(v, k, hit)),
        _ => {}
    }
}

/// The refusal for a tool call that names the token file in a path or a command, or `None`. Every tool call of a
/// model passes this before it runs. It stops the file tools and a shell command that spells the name or a pattern
/// for it. A command that builds the name from pieces is out of its reach; a sandbox is the answer to that.
pub fn protected_call(name: &str, args: &Value) -> Option<String> {
    let mut hit = false;
    walk_strings(args, "", &mut hit);
    hit.then(|| format!("NOT done. {} names the file with the MCP sign-in tokens. Penelope keeps that file from every model. The person signs in with penelope mcp login and out with penelope mcp logout.", name))
}

// ---------------------------------------------------------------- HTTP helpers

struct Answer {
    status: u16,
    challenge: String,
    body: String,
}

fn answer(result: Result<ureq::Response, ureq::Error>) -> Result<Answer, String> {
    match result {
        Ok(r) | Err(ureq::Error::Status(_, r)) => {
            let status = r.status();
            let challenge = r.header("www-authenticate").unwrap_or("").to_string();
            let mut body = String::new();
            let _ = r.into_reader().take(1 << 20).read_to_string(&mut body);
            Ok(Answer { status, challenge, body })
        }
        Err(e) => Err(format!("no answer: {}", e)),
    }
}

fn get_json(url: &str, local_server: bool) -> Result<Value, String> {
    if !endpoint_ok(url, local_server) {
        return Err(format!("{} is not an address this server may name (https only{})", plain(url), if local_server { "" } else { ", and not this machine" }));
    }
    let a = answer(crate::net::agent(20).get(url).set("Accept", "application/json").call())?;
    if a.status != 200 {
        return Err(format!("{} answered HTTP {}", url, a.status));
    }
    serde_json::from_str(a.body.trim()).map_err(|_| format!("{} did not answer JSON", url))
}

fn post_form(url: &str, pairs: &[(&str, &str)], basic: Option<(&str, &str)>, local_server: bool) -> Result<Answer, String> {
    if !endpoint_ok(url, local_server) {
        return Err(format!("{} is not an address this server may name (https only{})", plain(url), if local_server { "" } else { ", and not this machine" }));
    }
    let mut request = crate::net::agent(30).post(url).set("Content-Type", "application/x-www-form-urlencoded").set("Accept", "application/json");
    if let Some((id, secret)) = basic {
        let credentials = crate::brief::b64_encode(format!("{}:{}", pct(id), pct(secret)).as_bytes());
        request = request.set("Authorization", &format!("Basic {}", credentials));
    }
    answer(request.send_string(&form_body(pairs)))
}

/// One short, masked line of what a server said, for an error message.
fn said(text: &str) -> String {
    plain(&crate::privacy::mask(&text.chars().take(200).collect::<String>()).0)
}

// ---------------------------------------------------------------- discovery

/// Everything the login needs to know about one server and its authorization server.
pub struct Found {
    /// The `resource` parameter of RFC 8707.
    pub resource: String,
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    /// The scope to ask for: the challenge first, then the `scopes_supported` of the resource.
    pub scope: Option<String>,
    pub iss_parameter_supported: bool,
    pub auth_methods: Vec<String>,
}

struct Challenge {
    resource_metadata: Option<String>,
    scope: Option<String>,
}

/// The unauthenticated `initialize` that makes a server say what it wants.
fn read_challenge(server_url: &str) -> Result<Challenge, String> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "penelope", "version": env!("CARGO_PKG_VERSION")}}});
    let a = answer(crate::net::agent(20).post(server_url).set("Content-Type", "application/json")
        .set("Accept", "application/json, text/event-stream").set("MCP-Protocol-Version", "2025-06-18").send_string(&body.to_string()))?;
    if (200..300).contains(&a.status) {
        return Err("the server answered without a sign-in. It does not ask for OAuth (an API key goes in the headers of its entry).".to_string());
    }
    Ok(Challenge { resource_metadata: challenge_param(&a.challenge, "resource_metadata"), scope: challenge_param(&a.challenge, "scope").filter(|s| !s.is_empty()) })
}

fn same_issuer(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// The metadata of one authorization server. The first document that answers and names the same issuer wins.
fn as_metadata(issuer: &str, local_server: bool) -> Result<Value, String> {
    let mut last = String::from("no metadata address");
    for url in as_metadata_candidates(issuer) {
        match get_json(&url, local_server) {
            Ok(doc) if doc["issuer"].as_str().map(|i| same_issuer(i, issuer)).unwrap_or(false) => return Ok(doc),
            Ok(_) => last = format!("{} names another issuer than {}. It is not used.", url, issuer),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Discovery for the server at `server_url`.
pub fn discover(server_url: &str) -> Result<Found, String> {
    let challenge = read_challenge(server_url)?;
    let mut candidates = Vec::new();
    if let Some(url) = challenge.resource_metadata.clone() {
        candidates.push(url);
    }
    for url in resource_metadata_candidates(server_url) {
        if !candidates.contains(&url) {
            candidates.push(url);
        }
    }
    let local = loopback_server(server_url);
    let meta = candidates.iter().find_map(|url| get_json(url, local).ok().filter(|v| v.is_object()));
    let resource = canonical(server_url);
    let mut issuers: Vec<String> = Vec::new();
    let mut scopes_supported = None;
    if let Some(meta) = &meta {
        // The metadata must name this server as its resource, or a token for another resource could be requested.
        match meta["resource"].as_str() {
            Some(r) if resource_matches(server_url, r) => {}
            Some(r) => return Err(format!("the server names the resource {} and its own address is {}. They do not match, so no token is requested.", plain(r), resource)),
            None => return Err("the resource metadata of the server names no resource, so no token is requested.".to_string()),
        }
        issuers = meta["authorization_servers"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
        if issuers.is_empty() {
            return Err("the resource metadata of the server names no authorization server.".to_string());
        }
        scopes_supported = meta["scopes_supported"].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" ")).filter(|s| !s.is_empty());
    } else {
        // A server of the 2025-03 revision without resource metadata is its own authorization server.
        issuers.push(origin_of(server_url).ok_or_else(|| "the server url is no address".to_string())?);
    }
    let mut last = String::new();
    for issuer in &issuers {
        if !endpoint_ok(issuer, local) {
            last = format!("{} is not an address this server may name", plain(issuer));
            continue;
        }
        let doc = match as_metadata(issuer, local) {
            Ok(doc) => doc,
            Err(e) => { last = e; continue; }
        };
        let (Some(authorization_endpoint), Some(token_endpoint)) = (doc["authorization_endpoint"].as_str(), doc["token_endpoint"].as_str()) else {
            last = format!("the metadata of {} names no authorization or token endpoint", plain(issuer));
            continue;
        };
        for endpoint in [authorization_endpoint, token_endpoint] {
            if !endpoint_ok(endpoint, local) {
                return Err(format!("the authorization server names {}, which this server may not name (https only, and not this machine). Nothing is sent there.", plain(endpoint)));
            }
        }
        // PKCE with S256 must be announced. A server that does not list it, or lists nothing, is refused.
        if !doc["code_challenge_methods_supported"].as_array().map(|m| m.iter().any(|m| m.as_str() == Some("S256"))).unwrap_or(false) {
            return Err(format!("the authorization server {} does not announce PKCE with S256 in code_challenge_methods_supported. The login is refused.", plain(issuer)));
        }
        let registration = doc["registration_endpoint"].as_str().filter(|u| endpoint_ok(u, local)).map(str::to_string);
        return Ok(Found {
            resource, issuer: doc["issuer"].as_str().unwrap_or(issuer).to_string(),
            authorization_endpoint: authorization_endpoint.to_string(), token_endpoint: token_endpoint.to_string(),
            registration_endpoint: registration,
            scope: challenge.scope.or(scopes_supported),
            iss_parameter_supported: doc["authorization_response_iss_parameter_supported"].as_bool().unwrap_or(false),
            auth_methods: doc["token_endpoint_auth_methods_supported"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default(),
        });
    }
    Err(format!("no authorization server could be read: {}", said(&last)))
}

// ---------------------------------------------------------------- the client at the authorization server

struct Client {
    id: String,
    secret: Option<String>,
    method: String,
}

/// RFC 7591 with a loopback redirect. The answer gives the client id; a secret is kept if the server hands one out.
fn register(found: &Found, endpoint: &str, redirect_uri: &str, local_server: bool) -> Result<Client, String> {
    if !endpoint_ok(endpoint, local_server) {
        return Err(format!("{} is not an address this server may name", plain(endpoint)));
    }
    let body = json!({"client_name": "Penelope", "redirect_uris": [redirect_uri], "grant_types": ["authorization_code", "refresh_token"],
                      "response_types": ["code"], "token_endpoint_auth_method": "none", "application_type": "native"});
    let a = answer(crate::net::agent(30).post(endpoint).set("Content-Type", "application/json").set("Accept", "application/json").send_string(&body.to_string()))?;
    if !(200..300).contains(&a.status) {
        return Err(format!("the registration at {} answered HTTP {}: {}", plain(endpoint), a.status, said(&a.body)));
    }
    let value: Value = serde_json::from_str(a.body.trim()).map_err(|_| "the registration answer is no JSON".to_string())?;
    let id = value["client_id"].as_str().filter(|s| !s.is_empty()).ok_or("the registration answer holds no client_id")?.to_string();
    let secret = value["client_secret"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let method = pick_method(secret.is_some(), value["token_endpoint_auth_method"].as_str(), &found.auth_methods);
    Ok(Client { id, secret, method })
}

fn pick_method(has_secret: bool, announced: Option<&str>, supported: &[String]) -> String {
    if !has_secret {
        return "none".to_string();
    }
    match announced {
        Some("client_secret_post") => return "post".to_string(),
        Some("client_secret_basic") => return "basic".to_string(),
        _ => {}
    }
    if supported.iter().any(|m| m == "client_secret_basic") || supported.is_empty() { "basic".to_string() } else { "post".to_string() }
}

enum Failure {
    /// The server refused the grant (`invalid_grant` and the like): the sign-in is over.
    Rejected(String),
    /// No answer or an answer that is no token: a later try may work.
    Other(String),
}

/// One request to the token endpoint, with the client authentication of the entry.
fn token_call(endpoint: &str, client: &Client, mut pairs: Vec<(&str, String)>, local_server: bool) -> Result<Value, Failure> {
    let mut basic = None;
    match client.method.as_str() {
        "basic" => basic = Some((client.id.as_str(), client.secret.as_deref().unwrap_or(""))),
        "post" => {
            pairs.push(("client_id", client.id.clone()));
            pairs.push(("client_secret", client.secret.clone().unwrap_or_default()));
        }
        _ => pairs.push(("client_id", client.id.clone())),
    }
    let borrowed: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = post_form(endpoint, &borrowed, basic, local_server).map_err(Failure::Other)?;
    let value: Value = serde_json::from_str(a.body.trim()).unwrap_or(Value::Null);
    if a.status != 200 {
        let code = value["error"].as_str().unwrap_or("").to_string();
        let text = format!("the token endpoint answered HTTP {}{}{}", a.status, if code.is_empty() { String::new() } else { format!(" ({})", said(&code)) },
                           value["error_description"].as_str().map(|d| format!(": {}", said(d))).unwrap_or_default());
        // Only a 400 or 401 that says the grant or the client is no good ends the sign-in. A 429, a 408, a 5xx and every
        // other answer say "try again", and the refresh token stays.
        return Err(if matches!(a.status, 400 | 401) && matches!(code.as_str(), "invalid_grant" | "invalid_client") { Failure::Rejected(text) } else { Failure::Other(text) });
    }
    if value["access_token"].as_str().map(str::is_empty).unwrap_or(true) {
        return Err(Failure::Other("the token endpoint answered without an access_token".to_string()));
    }
    if let Some(kind) = value["token_type"].as_str() {
        if !kind.eq_ignore_ascii_case("bearer") {
            return Err(Failure::Other(format!("the token endpoint issued a {} token, and only Bearer is supported", said(kind))));
        }
    }
    Ok(value)
}

fn apply_tokens(entry: &mut Entry, value: &Value) {
    entry.access_token = value["access_token"].as_str().unwrap_or("").to_string();
    if let Some(refresh) = value["refresh_token"].as_str().filter(|s| !s.is_empty()) {
        entry.refresh_token = Some(refresh.to_string());
    }
    entry.expires_at = value["expires_in"].as_u64().or_else(|| value["expires_in"].as_str().and_then(|s| s.parse().ok())).map(|s| now() + s);
    if let Some(scope) = value["scope"].as_str().filter(|s| !s.is_empty()) {
        entry.scope = Some(scope.to_string());
    }
}

fn client_of(entry: &Entry) -> Client {
    Client { id: entry.client_id.clone(), secret: entry.client_secret.clone(), method: if entry.auth_method.is_empty() { "none".to_string() } else { entry.auth_method.clone() } }
}

// ---------------------------------------------------------------- login

#[derive(Clone)]
pub struct LoginOptions {
    pub client_id: Option<String>,
    pub scope: Option<String>,
    /// 0 picks a free port.
    pub port: u16,
    /// The origin of the authorization server, typed by the person (`--confirm ORIGIN`) where no question can be
    /// asked on a terminal. It counts as a yes when it names the origin of the issuer.
    pub confirm_origin: Option<String>,
    pub timeout: Duration,
    pub cancel: Option<std::sync::Arc<AtomicBool>>,
}

impl Default for LoginOptions {
    fn default() -> Self {
        LoginOptions { client_id: None, scope: None, port: 0, confirm_origin: None, timeout: LOGIN_TIMEOUT, cancel: None }
    }
}

/// The two things a login does outside the process: opening the browser and telling the person. Tests replace both.
pub struct LoginIo<'a> {
    pub open: &'a dyn Fn(&str) -> Result<(), String>,
    /// Shows the authorization server and the resource and returns the answer of the person. Called before any
    /// request goes to the authorization server and before the browser opens.
    pub confirm: &'a dyn Fn(&str) -> bool,
    pub say: &'a dyn Fn(&str),
}

/// Opens an http or https address with the program of the platform. Nothing else is ever opened. While Penelope
/// Desktop runs, the address goes into the built-in browser pane of the app, never to a system browser.
pub fn open_browser(url: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("only http and https addresses are opened".to_string());
    }
    if crate::screen::desktop_pane_mode() {
        return crate::screen::pane_open_url(url).map_err(|e| format!("the sign-in page was not opened: {}", e));
    }
    #[cfg(windows)]
    let child = Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    #[cfg(target_os = "macos")]
    let child = Command::new("open").arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let child = {
        let program = ["xdg-open", "sensible-browser", "x-www-browser"].into_iter().find(|name| crate::config::which(name).is_some())
            .ok_or_else(|| "no browser opener found (xdg-open, sensible-browser or x-www-browser)".to_string())?;
        Command::new(program).arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    };
    match child {
        Ok(mut child) => {
            std::thread::spawn(move || { let _ = child.wait(); });
            Ok(())
        }
        Err(e) => Err(format!("the browser did not start: {}", e)),
    }
}

fn authorization_url(found: &Found, client_id: &str, redirect_uri: &str, state: &str, challenge: &str, scope: Option<&str>) -> String {
    let mut pairs = vec![("response_type", "code"), ("client_id", client_id), ("redirect_uri", redirect_uri), ("state", state),
                         ("code_challenge", challenge), ("code_challenge_method", "S256"), ("resource", found.resource.as_str())];
    if let Some(scope) = scope {
        pairs.push(("scope", scope));
    }
    let joiner = if found.authorization_endpoint.contains('?') { '&' } else { '?' };
    format!("{}{}{}", found.authorization_endpoint, joiner, form_body(&pairs))
}

/// Waits for the one request of the browser on `/callback`. Other paths and wrong `Host` headers get an error page and
/// the wait goes on. The answer page claims nothing about the sign-in; the caller checks `state` first.
pub fn wait_for_callback(listener: &TcpListener, port: u16, state: &str, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Vec<(String, String)>, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
            return Err("the login was stopped".to_string());
        }
        if Instant::now() >= deadline {
            return Err(format!("no answer from the browser within {}. Nothing was stored. Run the login again.", duration_text(timeout.as_secs())));
        }
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => { std::thread::sleep(Duration::from_millis(25)); continue; }
            Err(e) => return Err(format!("the callback listener failed: {}", e)),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let Some((target, host)) = read_request(&mut stream) else { continue };
        let host_ok = host == format!("127.0.0.1:{}", port) || host == format!("localhost:{}", port);
        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        if !host_ok {
            respond(&mut stream, "400 Bad Request", "This address is not the sign-in callback.");
            continue;
        }
        if path != "/callback" {
            respond(&mut stream, "404 Not Found", "Nothing here.");
            continue;
        }
        // A request with another state, or none, is not the answer of this login: it cannot end the wait, so a page or a
        // local program cannot cancel a login by sending a bad request first.
        let pairs = parse_query(query);
        if !query_value(&pairs, "state").map(|got| ct_eq(got, state)).unwrap_or(false) {
            respond(&mut stream, "400 Bad Request", "This request does not belong to the sign-in. Penelope keeps waiting.");
            continue;
        }
        respond(&mut stream, "200 OK", "Penelope received the answer. Go back to the terminal. You can close this tab.");
        return Ok(pairs);
    }
}

/// The request target and the Host header of a GET request. None for anything else.
fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    while data.len() < 16 * 1024 && !data.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => data.extend_from_slice(&chunk[..n]),
        }
    }
    let text = String::from_utf8_lossy(&data).to_string();
    let mut lines = text.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    if parts.next()? != "GET" {
        respond(stream, "405 Method Not Allowed", "Only GET.");
        return None;
    }
    let target = parts.next()?.to_string();
    let host = lines.take_while(|l| !l.is_empty()).find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("host")).map(|(_, v)| v.trim().to_lowercase())).unwrap_or_default();
    Some((target, host))
}

fn respond(stream: &mut TcpStream, status: &str, text: &str) {
    let body = format!("<!doctype html><meta charset=\"utf-8\"><title>Penelope</title><p>{}</p>", text);
    let _ = write!(stream, "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}", status, body.len(), body);
    let _ = stream.flush();
}

/// Returns the first value for `key` from parsed callback query pairs.
pub fn query_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// The login of one server. Returns a line for the person; it never holds a token.
pub fn login_with(ctx: &Ctx, name: &str, options: &LoginOptions, io: &LoginIo, store: &Store) -> Result<String, String> {
    let (entry, _) = crate::plugins::server_entry(ctx, name).ok_or_else(|| format!("NOT signed in. No MCP server named {}. penelope mcp list shows the names.", name))?;
    if entry["command"].as_str().map(str::trim).unwrap_or("").len() > 0 || entry["url"].as_str().map(str::trim).unwrap_or("").is_empty() {
        return Err(format!("NOT signed in. {} is no HTTP server. A server started as a command takes its keys from env in its entry.", name));
    }
    let (url, missing) = crate::mcpclient::expand_vars(entry["url"].as_str().unwrap_or("").trim());
    if !missing.is_empty() {
        return Err(format!("NOT signed in. The url of {} needs {}.", name, missing.join(", ")));
    }
    if !secure_url(&url) {
        return Err(format!("NOT signed in. The url of {} must start with https:// (http:// is allowed for localhost only).", name));
    }
    if entry["headers"].as_object().map(|h| h.keys().any(|k| k.eq_ignore_ascii_case("authorization"))).unwrap_or(false) {
        return Err(format!("NOT signed in. {} sends its own Authorization header from its entry. Remove that header to sign in with OAuth.", name));
    }
    let previous = store.get(name);
    (io.say)(&format!("{}: asking {} what sign-in it wants", name, origin_of(&url).unwrap_or_default()));
    let found = discover(&url).map_err(|e| format!("NOT signed in. {}", e))?;
    let local = loopback_server(&url);

    // A resource server can name any authorization server, so the person sees which one it is before anything is sent
    // to it. A pinned issuer in the entry (`"oauth": {"issuer": "https://..."}`) is the standing yes.
    let pinned = entry["oauth"]["issuer"].as_str().map(str::trim).filter(|i| !i.is_empty());
    let trusted = match pinned {
        Some(pin) if same_issuer(pin, &found.issuer) => true,
        Some(pin) => return Err(format!("NOT signed in. {} names the authorization server {} and the entry pins {}. Nothing was sent to it.", name, plain(&found.issuer), plain(pin))),
        None => {
            let issuer_origin = origin_of(&found.issuer).unwrap_or_default();
            let named = options.confirm_origin.as_deref().map(|o| canonical(o) == issuer_origin).unwrap_or(false);
            let prompt = format!("{} asks you to sign in through another address.\n  authorization server: {}\n  sign-in page on:      {}\n  resource (the MCP server): {}\nOnly go on if you expect this authorization server.",
                                 name, plain(&found.issuer), plain(&origin_of(&found.authorization_endpoint).unwrap_or_default()), plain(&found.resource));
            if !named && !(io.confirm)(&prompt) {
                return Err(format!("NOT signed in. The authorization server {} was not confirmed. Nothing was sent to it. Pin it with \"oauth\": {{\"issuer\": \"{}\"}} in the entry, or run again with --confirm {}",
                                   plain(&found.issuer), plain(&found.issuer), issuer_origin));
            }
            true
        }
    };

    // Bind first: a registered redirect needs the real port.
    let listener = TcpListener::bind(("127.0.0.1", options.port)).map_err(|e| format!("NOT signed in. Cannot listen on 127.0.0.1:{}: {}", options.port, e))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect_uri = format!("http://127.0.0.1:{}/callback", port);

    let configured = entry["oauth"]["client_id"].as_str().map(str::to_string).filter(|s| !s.is_empty()).or_else(|| options.client_id.clone());
    let client = match configured {
        Some(id) => {
            let secret = entry["oauth"]["client_secret"].as_str().map(|s| crate::mcpclient::expand_vars(s).0).filter(|s| !s.is_empty());
            let method = pick_method(secret.is_some(), entry["oauth"]["token_endpoint_auth_method"].as_str(), &found.auth_methods);
            Client { id, secret, method }
        }
        None => match &found.registration_endpoint {
            Some(endpoint) => {
                (io.say)(&format!("{}: registering Penelope as a client at {}", name, origin_of(endpoint).unwrap_or_default()));
                register(&found, endpoint, &redirect_uri, local).map_err(|e| format!("NOT signed in. {}", e))?
            }
            None => return Err(format!("NOT signed in. {} offers no client registration. Register a client at the service with the redirect address http://127.0.0.1:PORT/callback and run: penelope mcp login {} --client-id ID --port PORT", name, name)),
        },
    };

    let verifier = b64url(&random_bytes(32)?);
    let state = b64url(&random_bytes(32)?);
    let scope = options.scope.clone().or_else(|| entry["oauth"]["scope"].as_str().map(str::to_string)).or(found.scope.clone())
        .or_else(|| previous.as_ref().and_then(|p| p.scope.clone()));
    let auth_url = authorization_url(&found, &client.id, &redirect_uri, &state, &pkce_challenge(&verifier), scope.as_deref());
    (io.say)(&format!("{}: sign in at this address (the browser opens by itself; if it does not, open it yourself):\n{}", name, plain(&auth_url)));
    if let Err(e) = (io.open)(&auth_url) {
        (io.say)(&format!("{}: the browser did not open ({}). Open the address above yourself.", name, said(&e)));
    }
    (io.say)(&format!("{}: waiting up to {} minutes for the answer on {}", name, options.timeout.as_secs() / 60, redirect_uri));
    let pairs = wait_for_callback(&listener, port, &state, options.timeout, options.cancel.as_deref())?;
    drop(listener);

    check_response(&pairs, &state, &found, trusted)?;
    if let Some(error) = query_value(&pairs, "error") {
        return Err(format!("NOT signed in. The service refused: {}{}", said(error), query_value(&pairs, "error_description").map(|d| format!(" ({})", said(d))).unwrap_or_default()));
    }
    let code = query_value(&pairs, "code").filter(|c| !c.is_empty()).ok_or("NOT signed in. The answer of the browser holds no code.")?.to_string();

    let value = token_call(&found.token_endpoint, &client, vec![("grant_type", "authorization_code".to_string()), ("code", code),
        ("redirect_uri", redirect_uri.clone()), ("code_verifier", verifier), ("resource", found.resource.clone())], local)
        .map_err(|f| match f { Failure::Rejected(t) | Failure::Other(t) => format!("NOT signed in. {}", t) })?;
    let mut stored = Entry {
        resource: canonical(&url), resource_param: found.resource.clone(), issuer: found.issuer.clone(), token_endpoint: found.token_endpoint.clone(),
        client_id: client.id.clone(), client_secret: client.secret.clone(), auth_method: client.method.clone(), signed_in_at: now(),
        scope: scope.clone(), ..Default::default()
    };
    apply_tokens(&mut stored, &value);
    let (expires, has_refresh) = (stored.expires_at, stored.refresh_token.is_some());
    store.put(name, stored)?;
    Ok(format!("signed in: {} ({}). {}{}. Stored in {} (mode 0600). penelope mcp logout {} removes it.", name, origin_of(&url).unwrap_or_default(),
               match expires { Some(at) => format!("The access token lasts {}", duration_text(at.saturating_sub(now()))), None => "The access token has no announced end".to_string() },
               if has_refresh { ", a refresh token renews it" } else { ", no refresh token was issued, so the sign-in ends with the token" },
               crate::files::show(store.path()), name))
}

/// The checks on the answer of the browser, before the code goes anywhere (RFC 9207). `trusted` is true when the
/// issuer is pinned in the entry or the person confirmed it. Without a trusted issuer an answer with no `iss` is refused.
fn check_response(pairs: &[(String, String)], state: &str, found: &Found, trusted: bool) -> Result<(), String> {
    if !query_value(pairs, "state").map(|got| ct_eq(got, state)).unwrap_or(false) {
        return Err("NOT signed in. The answer of the browser carries another state than this login sent. It is refused and nothing was stored.".to_string());
    }
    match query_value(pairs, "iss") {
        Some(iss) if iss != found.issuer => Err("NOT signed in. The answer names another issuer than the one this login asked. It is refused and nothing was stored.".to_string()),
        None if found.iss_parameter_supported => Err("NOT signed in. The authorization server announces the iss parameter and the answer has none. It is refused.".to_string()),
        None if !trusted => Err("NOT signed in. The answer carries no iss and the authorization server is neither pinned in the entry nor confirmed. It is refused.".to_string()),
        _ => Ok(()),
    }
}

/// The question on the terminal: the text, then y or N.
pub fn ask_on_terminal(prompt: &str) -> bool {
    eprint!("{}\nContinue? [y/N] ", prompt);
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

/// `login_with` for the real browser and the real token file. `confirm` asks the person; a frontend without a
/// terminal passes a function that shows the text and answers no, and the person then types `--confirm ORIGIN`.
pub fn login(ctx: &Ctx, name: &str, options: &LoginOptions, say: &dyn Fn(&str), confirm: &dyn Fn(&str) -> bool) -> Result<String, String> {
    login_with(ctx, name, options, &LoginIo { open: &open_browser, confirm, say }, &Store::standard())
}

/// The words after `penelope mcp login` or `/mcp login`: `NAME [--client-id ID] [--scope "a b"] [--port N]`.
pub fn login_command(ctx: &Ctx, args: &[String], say: &dyn Fn(&str), confirm: &dyn Fn(&str) -> bool, cancel: Option<std::sync::Arc<AtomicBool>>) -> Result<String, String> {
    let mut options = LoginOptions { cancel, ..Default::default() };
    let mut name = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--client-id" => options.client_id = Some(iter.next().ok_or("--client-id needs a value")?.clone()),
            "--scope" => options.scope = Some(iter.next().ok_or("--scope needs a value")?.clone()),
            "--port" => options.port = iter.next().and_then(|p| p.parse().ok()).ok_or("--port needs a number")?,
            "--confirm" => options.confirm_origin = Some(iter.next().ok_or("--confirm needs the origin of the authorization server")?.clone()),
            "--list" => return Ok(list_text(&Store::standard())),
            other if other.starts_with("--") => return Err(format!("unknown option {}. penelope mcp login NAME [--client-id ID] [--scope \"a b\"] [--port N] [--confirm ORIGIN] | login --list", other)),
            other if name.is_none() => name = Some(other.to_string()),
            _ => return Err("penelope mcp login takes one server name".to_string()),
        }
    }
    match name {
        Some(name) => login(ctx, &name, &options, say, confirm),
        None => Ok(list_text(&Store::standard())),
    }
}

/// `penelope mcp logout NAME`: the tokens of this server are deleted from the file. They are not revoked at the service.
pub fn logout(name: &str) -> String {
    match Store::standard().remove(name) {
        Ok(true) => format!("signed out: {}. The tokens are deleted here. They are not revoked at the service; remove the app in the account settings there to end them.", name),
        Ok(false) => format!("{} was not signed in", name),
        Err(e) => e,
    }
}

fn duration_text(seconds: u64) -> String {
    if seconds >= 86400 { format!("{} days", seconds / 86400) }
    else if seconds >= 3600 { format!("{} h {} min", seconds / 3600, seconds % 3600 / 60) }
    else if seconds >= 60 { format!("{} min", seconds / 60) }
    else { format!("{} s", seconds) }
}

/// How one entry stands now, in words.
fn state_text(entry: &Entry) -> String {
    let refresh = if entry.refresh_token.is_some() { "refresh token yes" } else { "refresh token no" };
    match entry.expires_at {
        _ if entry.access_token.is_empty() => "signed out (the sign-in was refused at the service)".to_string(),
        Some(at) if at > now() => format!("signed in, expires in {}, {}", duration_text(at - now()), refresh),
        Some(_) if entry.refresh_token.is_some() => format!("access token expired, {}: renewed at the next call", refresh),
        Some(_) => "expired, no refresh token".to_string(),
        None => format!("signed in, no announced end, {}", refresh),
    }
}

/// `penelope mcp login --list`.
pub fn list_text(store: &Store) -> String {
    let rows = store.names();
    if rows.is_empty() {
        return "no MCP server is signed in. penelope mcp login NAME signs one in (penelope mcp status --probe shows which ones ask for it)\n".to_string();
    }
    let mut out = format!("{} signed-in MCP servers ({})\n", rows.len(), crate::files::show(store.path()));
    for (name, entry) in rows {
        out.push_str(&format!("{} · {} · {}\n", name, origin_of(&entry.resource).unwrap_or(entry.resource.clone()), state_text(&entry)));
    }
    out
}

// ---------------------------------------------------------------- use in the HTTP client

/// What the client says when no sign-in is stored. The text is for the person and for the model: the model must ask the
/// person, never open a browser itself.
pub fn needs_sign_in(name: &str, detail: &str) -> String {
    format!("needs sign-in: MCP server {} {}. The person runs: penelope mcp login {} (in the interface: /mcp login {}). Do not run it and do not open a browser yourself.",
            name, detail, name, name)
}

fn expired(name: &str) -> String {
    format!("needs sign-in: sign-in expired, run penelope mcp login {} (in the interface: /mcp login {}). Do not run it and do not open a browser yourself.", name, name)
}

fn near_end(entry: &Entry) -> bool {
    entry.access_token.is_empty() || entry.expires_at.map(|at| now() + SKEW_SECS >= at).unwrap_or(false)
}

/// True when tokens for this server and this url are stored.
pub fn signed_in(name: &str, url: &str) -> bool {
    Store::standard().get(name).map(|e| e.resource == canonical(url) && (!e.access_token.is_empty() || e.refresh_token.is_some())).unwrap_or(false)
}

/// The bearer token to send to a server, renewed first when it ends within a minute. `Ok(None)` means no sign-in is
/// stored for this url, so no Authorization header is sent. An error is the text for the person.
pub fn bearer(name: &str, server_url: &str) -> Result<Option<String>, String> {
    let store = Store::standard();
    let Some(entry) = store.get(name) else { return Ok(None) };
    if entry.resource != canonical(server_url) {
        return Ok(None);
    }
    if near_end(&entry) {
        return renew(&store, name, server_url, &entry.access_token).map(Some);
    }
    register_secrets(&entry);
    Ok(Some(entry.access_token))
}

/// The server refused `rejected`. A fresh token comes from the refresh token, once. If another call renewed it in the
/// meantime, that token is used.
pub fn refresh_after_rejection(name: &str, server_url: &str, rejected: &str) -> Result<String, String> {
    renew(&Store::standard(), name, server_url, rejected)
}

fn renew(store: &Store, name: &str, server_url: &str, rejected: &str) -> Result<String, String> {
    let outcome = store.update(|servers| -> Result<String, String> {
        let Some(entry) = servers.get_mut(name) else { return Err(expired(name)) };
        if entry.resource != canonical(server_url) {
            return Err(expired(name));
        }
        if !entry.access_token.is_empty() && entry.access_token != rejected && !near_end(entry) {
            return Ok(entry.access_token.clone());
        }
        let Some(refresh) = entry.refresh_token.clone() else {
            entry.access_token.clear();
            return Err(expired(name));
        };
        let mut pairs = vec![("grant_type", "refresh_token".to_string()), ("refresh_token", refresh)];
        if !entry.resource_param.is_empty() {
            pairs.push(("resource", entry.resource_param.clone()));
        }
        match token_call(&entry.token_endpoint, &client_of(entry), pairs, loopback_server(&entry.resource)) {
            Ok(value) => {
                apply_tokens(entry, &value);
                Ok(entry.access_token.clone())
            }
            Err(Failure::Rejected(_)) => {
                entry.access_token.clear();
                entry.refresh_token = None;
                entry.expires_at = None;
                Err(expired(name))
            }
            // The refresh token stays: the service may be busy or the network down, and a later call can renew.
            Err(Failure::Other(text)) => Err(format!("MCP server {}: the sign-in could not be renewed now ({}). The stored sign-in is kept. Try again in a moment; if it keeps failing, run: penelope mcp login {}", name, text, name)),
        }
    })?;
    outcome
}

#[cfg(test)]
mod tests;
