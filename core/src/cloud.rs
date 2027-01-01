//! Hosted factories: the Laertes account backend and the agent that runs on a hosted server.
//!
//! The customer side stores a key `lae_...`, shows the plan and usage, and creates, stops, starts and deletes hosted
//! factories through the backend (`/api/v1/cloud/...`). The server side is `penelope cloud agent`: it polls the backend
//! with an agent token `lai_...`, turns every wanted factory into a local factory with the code of `factories.rs`
//! (profile copy, registry, systemd timer), and reports state, runs and last run back. The backend never starts a
//! process on the server; the agent is the only writer of the local registry for names it created.

use crate::config::Ctx;
use crate::factories;
use crate::i18n::{pick, Lang};
use serde_json::{json, Value};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// The account server of this build. `laertes.ai` lapsed in October 2026, and whoever registers it could collect sign-ins,
/// so `check_url` refuses it. When the domain is back, these addresses and `on_lapsed_domain` change together.
pub const DEFAULT_URL: &str = "https://62-83-75-122.sslip.io";
pub const PRICING_URL: &str = "https://62-83-75-122.sslip.io/#/pricing";
/// How long the terminal and Penelope Desktop wait for the browser. Long enough to reset a forgotten password first: the
/// link in that mail works for 30 minutes.
pub const BROWSER_WAIT: std::time::Duration = std::time::Duration::from_secs(45 * 60);
const MIN_POLL: u64 = 10;
const MAX_POLL: u64 = 600;
const DEFAULT_POLL: u64 = 60;
/// The base profile of a hosted factory that names none.
const DEFAULT_PROFILE: &str = "solo";

// ---------------------------------------------------------------- keys and addresses

/// `lae_` and 40 letters or digits.
pub fn valid_key(key: &str) -> bool {
    key.len() == 44 && key.starts_with("lae_") && key[4..].chars().all(|c| c.is_ascii_alphanumeric())
}

/// `lai_` and 40 letters or digits.
pub fn valid_agent_token(token: &str) -> bool {
    token.len() == 44 && token.starts_with("lai_") && token[4..].chars().all(|c| c.is_ascii_alphanumeric())
}

/// `pen_desk_` scoped desktop login token (48..=64 URL-safe chars).
pub fn valid_desktop_token(token: &str) -> bool {
    token.starts_with("pen_desk_")
        && (48..=64).contains(&token.len())
        && token[9..].chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Interactive customer API key (`lae_`) or scoped desktop login token (`pen_desk_`).
pub fn valid_customer_token(token: &str) -> bool {
    valid_key(token) || valid_desktop_token(token)
}

/// Prefix (`lae_`, `lai_`, or `pen_desk_`) and first 8 body chars. The rest never reaches a screen or log.
pub fn mask(key: &str) -> String {
    if let Some(rest) = key.strip_prefix("pen_desk_") {
        let head: String = rest.chars().take(8).collect();
        format!("pen_desk_{}...", head)
    } else if let Some(rest) = key.strip_prefix("lai_") {
        let head: String = rest.chars().take(8).collect();
        format!("lai_{}...", head)
    } else {
        let head: String = key.chars().skip(4).take(8).collect();
        format!("lae_{}...", head)
    }
}

/// The address of the backend: environment `LAERTES_API`, then the field `url` of the user file
/// `~/.config/penelope/cloud.json`, then the default. A project `.penelope/config.json` is never read for it, because
/// a cloned repository could point the key of the user at a server of its own. No trailing slash.
fn base_from(env: Option<String>, file_url: Option<String>) -> Result<String, String> {
    let url = env.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        .or_else(|| file_url.map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && !on_lapsed_domain(s)))
        .unwrap_or_else(|| DEFAULT_URL.to_string());
    check_url(&url)
}

/// True for an address on `laertes.ai`, the default of older builds.
pub fn on_lapsed_domain(address: &str) -> bool {
    let host = url::Url::parse(address.trim()).ok().and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase()));
    host.is_some_and(|h| h == "laertes.ai" || h.ends_with(".laertes.ai"))
}

/// `https://` always; `http://` only for `localhost` and `127.0.0.1`, where the traffic never leaves the machine.
/// Never `laertes.ai` (see `DEFAULT_URL`).
pub(crate) fn check_url(url: &str) -> Result<String, String> {
    let url = url.trim_end_matches('/');
    if on_lapsed_domain(url) {
        return Err(format!("the address {:?} is refused: laertes.ai does not belong to Laertes at the moment. The account server is {}.", url, DEFAULT_URL));
    }
    let bad = || format!("the address {:?} is refused: it must start with https:// (http:// only for localhost and 127.0.0.1)", url);
    let (secure, rest) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (true, rest),
        (None, Some(rest)) => (false, rest),
        _ => return Err(bad()),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains(char::is_whitespace) { return Err(bad()); }
    if !secure {
        let host = match authority.rsplit_once(':') {
            Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => h,
            _ => authority,
        };
        if host != "localhost" && host != "127.0.0.1" { return Err(bad()); }
    }
    Ok(url.to_string())
}

pub fn base_url() -> Result<String, String> {
    base_from(std::env::var("LAERTES_API").ok(), read_file_url(&key_file()))
}

/// The environment file of a hosted server: `root:penelope`, mode 0640, written by cloud-init. Factory runs of the user
/// `penelope` read the agent token and the address from it, because a systemd user timer does not get the environment
/// of the agent unit.
pub const AGENT_ENV: &str = "/etc/penelope/agent.env";

/// The model of the gateway that `provider use laertes` writes when no model is named.
pub const GATEWAY_MODEL: &str = "deepseek-v4.1-flash";

/// One `NAME=value` line of an environment file. Quotes around the value are dropped.
fn env_file_value(path: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        if key.trim() != name { return None; }
        let value = value.trim().trim_matches('"').trim_matches('\'').trim();
        Some(value.to_string()).filter(|v| !v.is_empty())
    })
}

// ---------------------------------------------------------------- the Laertes server switch

/// The one answer of every cloud command and of the Laertes provider while the switch is off.
pub const NOT_ACTIVE: &str = "Laertes servers are not active yet";

/// The public address of the Messages API of Laertes. Requests go to `{url}/v1/chat/completions`.
pub const MESSAGES_API_URL: &str = "https://62-83-75-122.sslip.io/api/v1/messages";

/// The user config that holds `laertes_server`. A project config is never read for it, because a cloned repository
/// could switch the server on or point the key of the user at a host of its own. Cached by `(path, mtime, len)`.
pub fn user_config() -> Option<Value> {
    type Entry = (PathBuf, Option<std::time::SystemTime>, u64, Value);
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<Entry>>> = std::sync::OnceLock::new();
    let path = crate::platform::penelope_home().join("config.json");
    let meta = std::fs::metadata(&path).ok()?;
    let mtime = meta.modified().ok();
    let len = meta.len();
    let lock = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if !cfg!(test) && !cfg!(feature = "test-fake") {
        if let Ok(guard) = lock.lock() {
            if let Some((ref cp, ref cm, cl, ref cv)) = *guard {
                if cp == &path && *cm == mtime && cl == len {
                    return Some(cv.clone());
                }
            }
        }
    }
    let val: Value = serde_json::from_str(&crate::config::config_text(&path).ok()?).ok()?;
    if !cfg!(test) && !cfg!(feature = "test-fake") {
        if let Ok(mut guard) = lock.lock() {
            *guard = Some((path, mtime, len, val.clone()));
        }
    }
    Some(val)
}

/// `LAERTES_SERVER_ENABLED` (1/true/on or 0/false/off) wins over the field `laertes_server.enabled` of the user config.
/// Default off.
fn enabled_from(env: Option<String>, config: Option<&Value>) -> bool {
    match env.map(|s| s.trim().to_lowercase()).as_deref() {
        Some("1" | "true" | "on" | "yes") => return true,
        Some("0" | "false" | "off" | "no") => return false,
        _ => {}
    }
    config.map(|c| c["laertes_server"]["enabled"].as_bool() == Some(true)).unwrap_or(false)
}

/// True when the master switch `laertes_server.enabled` is on. Nothing reaches a Laertes server while it is off.
pub fn server_enabled() -> bool {
    enabled_from(std::env::var("LAERTES_SERVER_ENABLED").ok(), user_config().as_ref())
}

/// The first line of every entry point that talks to a Laertes server: `Err(NOT_ACTIVE)` while the switch is off.
pub fn require_server() -> Result<(), String> {
    if server_enabled() { Ok(()) } else { Err(NOT_ACTIVE.to_string()) }
}

/// `LAERTES_MESSAGES_API_URL`, then the field `laertes_server.messages_api_url`, then `MESSAGES_API_URL`. No trailing slash.
///
/// The key, the prompts and the own provider key go to this address. The settings file is a file a model could edit
/// if a check failed, so it may name only the server of `DEFAULT_URL` or the local machine. Any other host takes the
/// environment variable, which a model cannot set in the process of the person. A saved address on the lapsed domain,
/// the default of older builds, counts as not set.
fn messages_url_from(env: Option<String>, config: Option<&Value>) -> Result<String, String> {
    let pick = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(url) = pick(env) {
        return check_url(&url);
    }
    match pick(config.and_then(|c| c["laertes_server"]["messages_api_url"].as_str().map(str::to_string))).filter(|u| !on_lapsed_domain(u)) {
        Some(url) => {
            let url = check_url(&url)?;
            if trusted_host(&url) {
                Ok(url)
            } else {
                Err(format!("the address {:?} in the settings file is refused: it must be on {} or localhost. For another host set LAERTES_MESSAGES_API_URL.", url, DEFAULT_URL))
            }
        }
        None => check_url(MESSAGES_API_URL),
    }
}

pub fn allow_dev_site() -> bool {
    cfg!(test)
        || cfg!(feature = "test-fake")
        || std::env::var("LAERTES_ALLOW_DEV_SITE")
            .map(|v| v.trim() == "1")
            .unwrap_or(false)
}

/// The environment variable that names one self-hosted Laertes server, for example `https://62-83-75-122.sslip.io`.
/// Only the environment counts: a settings file is a file a model could edit, the process environment of the person
/// is not.
pub const SELF_HOSTED_SITE_ENV: &str = "LAERTES_SELF_HOSTED_SITE";

/// True when `url` is https and has the same host and port as the https origin `site`. `site` must be a bare origin:
/// no user name, password, query, fragment or path.
pub fn is_self_hosted_with(url: &str, site: Option<&str>) -> bool {
    let Some(site) = site.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let (Ok(want), Ok(got)) = (url::Url::parse(site), url::Url::parse(url.trim())) else {
        return false;
    };
    let bare = |u: &url::Url| {
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.host_str().is_some()
    };
    if !bare(&want) || !bare(&got) || want.query().is_some() || want.fragment().is_some() || want.path() != "/" {
        return false;
    }
    want.host_str().map(str::to_ascii_lowercase) == got.host_str().map(str::to_ascii_lowercase)
        && want.port_or_known_default() == got.port_or_known_default()
}

/// `is_self_hosted_with` against `LAERTES_SELF_HOSTED_SITE`.
pub fn is_self_hosted(url: &str) -> bool {
    is_self_hosted_with(url, std::env::var(SELF_HOSTED_SITE_ENV).ok().as_deref())
}

/// The server of `DEFAULT_URL` (HTTPS only), the one self-hosted server of `LAERTES_SELF_HOSTED_SITE` (HTTPS only), or
/// loopback (`localhost` / `127.0.0.1` / `::1`) only under `cfg!(test)`, `test-fake`, or explicit
/// `LAERTES_ALLOW_DEV_SITE=1`. No subdomain counts: `1-2-3-4.62-83-75-122.sslip.io` can lead to another machine.
pub fn trusted_host(url: &str) -> bool {
    trusted_host_with_dev(url, allow_dev_site())
}

pub fn trusted_host_with_dev(url: &str, allow_dev: bool) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(raw_host) = parsed.host_str() else {
        return false;
    };
    let host = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1") {
        return allow_dev;
    }
    is_self_hosted_with(trimmed, Some(DEFAULT_URL)) || is_self_hosted(trimmed)
}

/// The base of the model requests while the switch is on: the Messages API address with `/v1`, so the request code
/// that adds `/chat/completions` (or `/models`) reaches `{url}/v1/chat/completions`. Never taken from a project config.
pub fn gateway_base() -> Result<String, String> {
    require_server()?;
    Ok(format!("{}/v1", messages_url_from(std::env::var("LAERTES_MESSAGES_API_URL").ok(), user_config().as_ref())?))
}

/// One id per logical request. A retry of the same request sends the same id, so the server counts it once.
pub fn idempotency_key() -> String {
    let bytes = crate::mcpauth::random_bytes(16).unwrap_or_else(|_| {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        n.to_le_bytes().repeat(2)
    });
    let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

/// The key for the model gateway: `LAERTES_API_KEY`, the key file, `auth::get("laertes")`, `LAERTES_AGENT_TOKEN`,
/// then the token line of the agent file. Only well-formed keys (`lae_` / `pen_desk_`) and tokens (`lai_`) count.
pub fn gateway_key() -> Option<String> {
    gateway_key_from_all(
        std::env::var("LAERTES_API_KEY").ok(),
        read_key_file(&key_file()),
        Some(crate::auth::get("laertes")),
        std::env::var("LAERTES_AGENT_TOKEN").ok(),
        env_file_value(Path::new(AGENT_ENV), "LAERTES_AGENT_TOKEN"),
    )
}

#[cfg(test)]
fn gateway_key_from(env_key: Option<String>, file_key: Option<String>, env_token: Option<String>, file_token: Option<String>) -> Option<String> {
    gateway_key_from_all(env_key, file_key, None, env_token, file_token)
}

fn gateway_key_from_all(
    env_key: Option<String>,
    file_key: Option<String>,
    auth_key: Option<String>,
    env_token: Option<String>,
    file_token: Option<String>,
) -> Option<String> {
    let key = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| valid_customer_token(s));
    let token = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| valid_agent_token(s));
    key(env_key)
        .or_else(|| key(file_key))
        .or_else(|| key(auth_key))
        .or_else(|| token(env_token))
        .or_else(|| token(file_token))
}

/// Points main, weak and scout of a hosted server at the model gateway, so factory runs use the quota of the
/// instance owner. A slot that already names a gateway model keeps its model. Returns the slots it changed.
pub fn ensure_gateway(ctx: &mut Ctx) -> Result<Vec<&'static str>, String> {
    require_server()?;
    let mut changed = Vec::new();
    for slot in ["main", "weak", "scout"] {
        if crate::providers::is_gateway(&ctx.cfg[slot]) { continue; }
        let p = crate::providers::get("laertes").ok_or("the table has no entry laertes")?;
        let mut value = crate::providers::setting(p, Some(GATEWAY_MODEL), None, None)?;
        value["headers"] = json!({"X-Laertes-Role": slot});
        ctx.cfg[slot] = value;
        changed.push(slot);
    }
    if !changed.is_empty() {
        crate::config::save_keys(ctx, &changed)?;
    }
    Ok(changed)
}

pub fn key_file() -> PathBuf {
    match std::env::var("PENELOPE_CLOUD_FILE").ok().filter(|p| !p.trim().is_empty()) {
        Some(p) => PathBuf::from(p),
        None => crate::platform::sign_in_home().join(".config").join("penelope").join("cloud.json"),
    }
}

fn read_file_url(path: &Path) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    v["url"].as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn read_key_file(path: &Path) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    v["key"].as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn write_key_file_with_url(path: &Path, key: &str, url: Option<&str>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
    }
    // A specified `url` updates cloud.json; otherwise any saved `url` stays so logins remember the host.
    let mut body = json!({"key": key});
    if let Some(saved_url) = url.map(str::to_string).or_else(|| read_file_url(path)) {
        body["url"] = json!(saved_url);
    }
    let text = serde_json::to_string_pretty(&body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)
            .map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
        file.write_all(text.as_bytes()).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
        // A file that existed before keeps its old mode through `open`; set it again.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("cannot protect {}: {}", path.display(), e))?;
    }
    #[cfg(not(unix))]
    std::fs::write(path, text).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    Ok(())
}

fn write_key_file(path: &Path, key: &str) -> Result<(), String> {
    write_key_file_with_url(path, key, None)
}

/// The customer key: `LAERTES_API_KEY` wins, else the key file.
pub fn load_key() -> Option<String> {
    std::env::var("LAERTES_API_KEY").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).or_else(|| read_key_file(&key_file()))
}

fn need_key() -> Result<String, String> {
    let key = load_key().ok_or_else(|| "no key. Run `penelope cloud login` or `penelope cloud device-login` in a terminal, or set LAERTES_API_KEY.".to_string())?;
    if !valid_customer_token(&key) {
        return Err(format!("the key {} is not a valid Laertes key (lae_... or pen_desk_...). Run `penelope cloud login`.", mask(&key)));
    }
    Ok(key)
}

// ---------------------------------------------------------------- HTTP

struct ApiError {
    status: u16,
    text: String,
}

fn call(method: &str, url: &str, token: Option<&str>, body: Option<&Value>) -> Result<Value, ApiError> {
    let mut request = crate::net::agent(30).request(method, url).set("Accept", "application/json");
    if let Some(t) = token {
        request = request.set("Authorization", &format!("Bearer {}", t));
    }
    let result = match body {
        Some(b) => request.send_json(b.clone()),
        None => request.call(),
    };
    match result {
        Ok(response) => Ok(response.into_json::<Value>().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(status, response)) => {
            let body = response.into_json::<Value>().unwrap_or(Value::Null);
            let text = body["error"].as_str().map(str::to_string).unwrap_or_else(|| format!("the server answered {}", status));
            Err(ApiError { status, text })
        }
        Err(e) => Err(ApiError { status: 0, text: format!("cannot reach {}: {}", url, e) }),
    }
}

fn explain(e: &ApiError) -> String {
    match e.status {
        401 => format!("{} The key was refused. Run `penelope cloud login` with a current key.", e.text),
        402 => format!("{} Hosted plans are listed by `penelope cloud plans` and at {}.", e.text, PRICING_URL),
        _ => e.text.clone(),
    }
}

fn get(base: &str, path: &str, token: Option<&str>) -> Result<Value, String> {
    call("GET", &format!("{}/api/v1{}", base, path), token, None).map_err(|e| explain(&e))
}

// ---------------------------------------------------------------- customer commands

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

fn number(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
}

/// A field that is a string or a number, as text. The backend sends the instance id as a number.
fn text_of(v: &Value, key: &str) -> String {
    match &v[key] {
        Value::String(t) => t.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn count(v: &Value, key: &str) -> String {
    number(&v[key]).map(|n| n.to_string()).unwrap_or_else(|| "-".to_string())
}

/// Apps are planned, not hosted. `max_apps` is null when a plan has none.
fn apps_text(plan: &Value) -> String {
    match number(&plan["max_apps"]) {
        Some(n) => format!("apps: {} planned", n),
        None => "apps: none planned".to_string(),
    }
}

fn when(v: &Value) -> String {
    match number(v) {
        Some(0) | None => v.as_str().map(str::to_string).unwrap_or_else(|| "never".to_string()),
        Some(n) => crate::sessions::stamp(n),
    }
}

fn schedule_of(f: &Value) -> String {
    if let Some(e) = f["every"].as_str().filter(|x| !x.is_empty()) { return format!("every {}", e); }
    if let Some(a) = f["at"].as_str().filter(|x| !x.is_empty()) { return format!("daily at {}", a); }
    if let Some(c) = f["cron"].as_str().filter(|x| !x.is_empty()) { return format!("cron {}", c); }
    "no schedule".to_string()
}

fn factory_rows(list: &[Value]) -> String {
    let mut out = format!("{:<14} {:<14} {:<20} {:<9} {:>4}  {}\n", "name", "profile", "schedule", "state", "runs", "last");
    for f in list {
        let (st, desired) = (s(f, "state"), s(f, "desired"));
        let st = if st.is_empty() { "pending" } else { st };
        let state = if desired == "stopped" && st != "stopped" || desired == "deleted" { format!("{}>{}", st, desired) } else { st.to_string() };
        out.push_str(&format!("{:<14} {:<14} {:<20} {:<9} {:>4}  {}\n", s(f, "name"), s(f, "profile"), schedule_of(f), state,
                              number(&f["runs"]).unwrap_or(0), when(&f["last_run"])));
        if !s(f, "message").is_empty() {
            out.push_str(&format!("{:<14} {}\n", "", s(f, "message")));
        }
    }
    out
}

fn status_text(base: &str, key: &str, v: &Value) -> String {
    let (plan, usage) = (&v["plan"], &v["usage"]);
    let mut out = format!("Laertes cloud · {}\nkey {}\n\n", base, mask(key));
    out.push_str(&format!("plan: {} ({}, {})\n  factories: up to {} · tokens per month: {} · {}\n", s(plan, "name"), s(plan, "slug"), s(plan, "kind"),
                          count(plan, "max_factories"), count(plan, "monthly_tokens"), apps_text(plan)));
    out.push_str(&format!("tokens {}: used {} of {} · {} left\n", s(usage, "month"), count(usage, "laertes_tokens"), count(usage, "limit"), count(usage, "remaining")));
    let instances = v["instances"].as_array().cloned().unwrap_or_default();
    out.push_str(&format!("\nInstances ({})\n", instances.len()));
    if instances.is_empty() { out.push_str("  none\n"); }
    for i in &instances {
        out.push_str(&format!("  {:<10} {:<10} {:<24} {} vCPU · {} GB · {} · since {}\n", text_of(i, "id"), s(i, "status"), s(i, "host"),
                              count(i, "vcpu"), count(i, "ram_gb"), s(i, "region"), s(i, "created_at")));
    }
    let factories = v["factories"].as_array().cloned().unwrap_or_default();
    out.push_str(&format!("\nFactories ({})\n", factories.len()));
    if factories.is_empty() { out.push_str("  none. Start one with: penelope factory new NAME --cloud --every 3h --goal \"...\"\n"); } else { out.push_str(&factory_rows(&factories)); }
    out
}

fn plans_text(base: &str, v: &Value) -> String {
    let plans = v["plans"].as_array().cloned().unwrap_or_default();
    let mut out = format!("Laertes plans · {}\n\n", base);
    if plans.is_empty() { out.push_str("no plan listed\n"); }
    for p in &plans {
        let vat = if v["vat_included"].as_bool().unwrap_or(false) { " incl. VAT" } else { "" };
        out.push_str(&format!("{} ({}, {}) · {}{}\n  tokens per month: {} · {} vCPU · {} GB · factories: up to {} · desktop: {} · {}\n",
                              s(p, "name"), s(p, "slug"), s(p, "kind"), s(p, "price_text"), vat, count(p, "monthly_tokens"), count(p, "vcpu"), count(p, "ram_gb"),
                              count(p, "max_factories"), if p["desktop"].as_bool().unwrap_or(false) { "yes" } else { "no" }, apps_text(p)));
        if !s(p, "description").is_empty() { out.push_str(&format!("  {}\n", s(p, "description"))); }
        for f in p["features"].as_array().into_iter().flatten().filter_map(|f| f.as_str()) { out.push_str(&format!("  - {}\n", f)); }
    }
    if v["orderable"].as_bool() == Some(false) {
        out.push_str("\nOrdering is not open yet.\n");
    } else {
        out.push_str(&format!("\nOrder at {}\n", PRICING_URL));
    }
    out
}

/// Reads one key from `input`, checks the format and the account, and saves it.
fn login_with(base: &str, input: &mut dyn BufRead, path: &Path, prompt: bool) -> Result<String, String> {
    if prompt {
        eprint!("Laertes key (lae_... or pen_desk_...): ");
        let _ = std::io::stderr().flush();
    }
    let mut line = String::new();
    input.read_line(&mut line).map_err(|e| format!("cannot read the key: {}", e))?;
    let key = line.trim().to_string();
    if key.is_empty() {
        return Err("no key given. Pipe it in (`penelope cloud login < keyfile`), use `penelope cloud device-login`, or type it at the prompt.".to_string());
    }
    if !valid_customer_token(&key) {
        return Err("that is not a Laertes key (expected lae_... or pen_desk_...).".to_string());
    }
    let account = if valid_desktop_token(&key) {
        call("GET", &format!("{}/api/desktop/me", base), Some(&key), None).map_err(|e| explain(&e))?
    } else {
        get(base, "/cloud", Some(&key))?
    };
    write_key_file(path, &key)?;
    let plan = account["plan"]["name"].as_str().or_else(|| account["plan"].as_str()).unwrap_or("");
    Ok(format!("logged in with key {} · plan {} · saved to {}\n", mask(&key), plan, path.display()))
}

pub fn login(_ctx: &Ctx) -> Result<String, String> {
    require_server()?;
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    login_with(&base_url()?, &mut stdin.lock(), &key_file(), terminal)
}

/// Account identity and plan returned by Laertes OAuth, Device-Code, or `/api/desktop/me`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSession {
    pub email: String,
    pub plan: String,
    pub site: String,
    /// The display name of the profile; empty when the account has none.
    pub name: String,
}

impl AccountSession {
    /// What the terminal calls the account: the display name, never the e-mail address or a part of it.
    pub fn label(&self, lang: Lang) -> String {
        if self.name.is_empty() {
            pick(lang, "your profile", "Dein Profil", "tu perfil").to_string()
        } else {
            self.name.clone()
        }
    }
}

/// The closing line of `penelope login laertes`: account, plan and server.
pub fn signed_in_line(session: &AccountSession, lang: Lang) -> String {
    let (who, plan, site) = (session.label(lang), &session.plan, &session.site);
    pick(
        lang,
        format!("laertes: signed in as {} · plan: {} · {}", who, plan, site),
        format!("laertes: angemeldet als {} · Plan: {} · {}", who, plan, site),
        format!("laertes: sesión iniciada como {} · plan: {} · {}", who, plan, site),
    )
}

/// Progress milestones reported while signing into a Laertes account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginStep {
    PreparingCallback { redirect_uri: String },
    OpeningBrowser { authorize_url: String },
    WaitingForBrowser,
    ExchangingCode,
    Verified(AccountSession),
}

fn site_url_from(
    override_site: Option<&str>,
    env_site: Option<String>,
    env_api: Option<String>,
    ctx_site: Option<&str>,
    home_site: Option<&str>,
    file_url: Option<String>,
    is_home_root: bool,
) -> String {
    let pick = |raw: Option<&str>, enforce_trusted: bool| -> Option<String> {
        let s = raw?.trim();
        if s.is_empty() {
            return None;
        }
        let clean = check_url(s).ok()?;
        if enforce_trusted && !trusted_host(&clean) {
            return None;
        }
        Some(clean)
    };
    pick(override_site, false)
        .or_else(|| pick(env_site.as_deref(), false))
        .or_else(|| pick(env_api.as_deref(), false))
        .or_else(|| pick(ctx_site, !is_home_root))
        .or_else(|| pick(home_site, false))
        .or_else(|| pick(file_url.as_deref(), false))
        .unwrap_or_else(|| DEFAULT_URL.to_string())
}

/// Resolves the Laertes web/account site URL for OAuth, Device-Code, and account verification.
pub fn site_url(ctx: &Ctx, override_site: Option<&str>) -> String {
    let home_cfg = user_config();
    let is_home_root = ctx.root == crate::platform::penelope_home();
    site_url_from(
        override_site,
        std::env::var("LAERTES_SITE").ok(),
        std::env::var("LAERTES_API").ok(),
        if is_home_root { ctx.cfg["onboarding"]["site"].as_str() } else { None },
        home_cfg.as_ref().and_then(|c| c["onboarding"]["site"].as_str()),
        read_file_url(&key_file()),
        is_home_root,
    )
}

/// Returns the saved Laertes account/customer token (`lae_...` or `pen_desk_...`) from env, cloud.json, or keyring.
pub fn customer_token() -> Option<String> {
    if let Some(k) = load_key().filter(|k| valid_customer_token(k)) {
        return Some(k);
    }
    let stored = crate::auth::get("laertes").trim().to_string();
    if valid_customer_token(&stored) {
        Some(stored)
    } else {
        None
    }
}

/// The tokens of signed-in accounts (`pen_desk_...`), from the same places as `customer_token` and in that order. There
/// can be two: a sign-in of Penelope Desktop reaches the key store and leaves the key file as it is. An API key
/// (`lae_...`) pays for requests and is no sign-in.
pub fn sign_in_tokens() -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let places = [std::env::var("LAERTES_API_KEY").ok(), read_key_file(&key_file()), Some(crate::auth::get("laertes"))];
    for token in places.into_iter().flatten().map(|s| s.trim().to_string()).filter(|s| valid_desktop_token(s)) {
        if !found.contains(&token) { found.push(token); }
    }
    found
}

/// Why `account_access` has no answer.
#[derive(Debug, PartialEq, Eq)]
pub enum AccessError {
    /// The server does not know the token (any more).
    SignedOut,
    Failed(String),
}

/// Asks the account server who the token belongs to and whether this account may use Penelope.
pub fn account_access(base: &str, token: &str) -> Result<(AccountSession, bool), AccessError> {
    let url = format!("{}/api/desktop/me", check_url(base).map_err(AccessError::Failed)?);
    let answer = crate::net::agent(10).get(&url).set("Accept", "application/json").set("Authorization", &format!("Bearer {}", token)).call();
    match answer {
        Ok(response) => {
            let body = response.into_json::<Value>().map_err(|e| AccessError::Failed(format!("{}: {}", url, e)))?;
            Ok((parse_account_session(&body, base), body["access"]["state"].as_str() == Some("open")))
        }
        Err(ureq::Error::Status(401, _)) => Err(AccessError::SignedOut),
        Err(ureq::Error::Status(status, _)) => Err(AccessError::Failed(format!("{} answered {}", url, status))),
        Err(e) => Err(AccessError::Failed(format!("{}: {}", url, e))),
    }
}

/// True on a hosted server of Laertes: cloud-init wrote its agent token. The backend decides what runs there.
pub fn is_hosted_server() -> bool {
    env_file_value(Path::new(AGENT_ENV), "LAERTES_AGENT_TOKEN").is_some_and(|t| valid_agent_token(&t))
}

fn parse_account_session(body: &Value, base: &str) -> AccountSession {
    let email = body["user"]["email"].as_str()
        .or_else(|| body["email"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let plan = body["plan"]["name"].as_str()
        .or_else(|| body["plan"].as_str())
        .or_else(|| body["user"]["plan"]["name"].as_str())
        .unwrap_or("-")
        .trim()
        .to_string();
    let name = body["profile"]["display_name"].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_string();
    AccountSession { email, plan, site: base.to_string(), name }
}

/// Writes the account into the global `config.json`, which Penelope Desktop shares. `access` is the last answer of the
/// server (`open`, `locked`, or empty when it was not asked for this sign-in). `by` marks a state of the terminal
/// client: the desktop app drops the field when it writes its own sign-in.
pub(crate) fn save_onboarding_at(penelope_home: &Path, ctx: &mut Ctx, account: &str, access: &str, email: &str, plan: &str, site: &str) -> Result<(), String> {
    if !ctx.cfg["onboarding"].is_object() {
        ctx.cfg["onboarding"] = json!({});
    }
    ctx.cfg["onboarding"]["account"] = json!(account);
    ctx.cfg["onboarding"]["access"] = json!(access);
    ctx.cfg["onboarding"]["by"] = json!(if account.is_empty() { "" } else { "cli" });
    ctx.cfg["onboarding"]["email"] = json!(email);
    ctx.cfg["onboarding"]["plan"] = json!(plan);
    ctx.cfg["onboarding"]["site"] = json!(site);

    let home_ctx = Ctx {
        root: penelope_home.to_path_buf(),
        cfg: json!({"onboarding": ctx.cfg["onboarding"]}),
    };
    crate::config::save_paths(
        &home_ctx,
        &[
            &["onboarding", "account"],
            &["onboarding", "access"],
            &["onboarding", "by"],
            &["onboarding", "email"],
            &["onboarding", "plan"],
            &["onboarding", "site"],
        ],
    )
}

fn persist_account_login(
    penelope_home: &Path,
    key_path: &Path,
    ctx: &mut Ctx,
    base: &str,
    token: &str,
    session: &AccountSession,
    use_auth_store: bool,
) -> Result<(), String> {
    if !valid_customer_token(token) {
        return Err(pick(
            crate::i18n::of(&ctx.cfg),
            "The server returned an invalid desktop or customer token.",
            "Der Server hat ein ungültiges Desktop-/Kunden-Token zurückgegeben.",
            "El servidor devolvió un token de escritorio o de cliente no válido.",
        )
        .to_string());
    }
    let save_url = if base == DEFAULT_URL && read_file_url(key_path).is_none() { None } else { Some(base) };
    write_key_file_with_url(key_path, token, save_url)?;
    if use_auth_store {
        crate::auth::store("laertes", token)?;
    }
    save_onboarding_at(penelope_home, ctx, "connected", "", &session.email, &session.plan, base)?;
    if !session.name.is_empty() {
        ctx.cfg["onboarding"]["name"] = json!(session.name);
        let home = Ctx { root: penelope_home.to_path_buf(), cfg: json!({"onboarding": {"name": session.name}}) };
        crate::config::save_paths(&home, &[&["onboarding", "name"]])?;
    }
    Ok(())
}

fn client_host_label() -> String {
    let host = std::env::var("HOSTNAME").ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match host {
        Some(h) => format!("Penelope CLI ({})", h),
        None => "Penelope CLI".to_string(),
    }
}

fn revoke_remote_if_desktop(base: &str, token: &str) -> String {
    if !valid_desktop_token(token) {
        return String::new();
    }
    match crate::net::agent(5)
        .post(&format!("{}/api/desktop/logout", base))
        .set("Accept", "application/json")
        .set("Authorization", &format!("Bearer {}", token))
        .send_json(json!({}))
    {
        Ok(_) => " (remote token revoked)".to_string(),
        Err(_) => " (remote revocation offline/skipped)".to_string(),
    }
}

/// Inner OAuth 2.0 Authorization Code + PKCE S256 loopback login parameterized for unit tests.
#[allow(clippy::too_many_arguments)]
fn login_oauth_with(
    penelope_home: &Path,
    key_path: &Path,
    ctx: &mut Ctx,
    base: &str,
    timeout: std::time::Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    use_auth_store: bool,
    open_fn: &dyn Fn(&str) -> Result<(), String>,
    mut on_step: impl FnMut(LoginStep),
) -> Result<AccountSession, String> {
    let lang = crate::i18n::of(&ctx.cfg);
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| {
        let what = pick(
            lang,
            "The local callback port on 127.0.0.1 could not be opened",
            "Lokaler Callback-Port auf 127.0.0.1 konnte nicht geöffnet werden",
            "No se pudo abrir el puerto local de callback en 127.0.0.1",
        );
        format!("{}: {}", what, e)
    })?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect_uri = format!("http://127.0.0.1:{}/callback", port);
    on_step(LoginStep::PreparingCallback { redirect_uri: redirect_uri.clone() });

    let verifier = crate::mcpauth::b64url(&crate::mcpauth::random_bytes(32)?);
    let challenge = crate::mcpauth::pkce_challenge(&verifier);
    let state = crate::mcpauth::b64url(&crate::mcpauth::random_bytes(32)?);
    let client_name = client_host_label();
    let query = crate::mcpauth::form_body(&[
        ("client_id", "penelope-desktop"),
        ("redirect_uri", &redirect_uri),
        ("response_type", "code"),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("client_name", &client_name),
    ]);
    let authorize_url = format!("{}/oauth/authorize/?{}", base, query);
    on_step(LoginStep::OpeningBrowser { authorize_url: authorize_url.clone() });
    let _ = open_fn(&authorize_url);
    on_step(LoginStep::WaitingForBrowser);

    let pairs = crate::mcpauth::wait_for_callback(&listener, port, &state, timeout, cancel)?;
    drop(listener);

    if let Some(err) = crate::mcpauth::query_value(&pairs, "error") {
        let desc = crate::mcpauth::query_value(&pairs, "error_description").unwrap_or("");
        if err == "access_denied" {
            return Err(pick(lang, "The sign-in was cancelled in the browser.", "Anmeldung im Browser abgebrochen.", "El inicio de sesión se canceló en el navegador.").to_string());
        }
        return Err(if desc.is_empty() { format!("{}: {}", pick(lang, "OAuth error", "OAuth-Fehler", "Error de OAuth"), err) } else { format!("{} ({})", desc, err) });
    }
    let code = crate::mcpauth::query_value(&pairs, "code")
        .filter(|c| !c.is_empty())
        .ok_or_else(|| {
            pick(lang, "The browser answer has no authorization code.", "Browser-Antwort enthält keinen Autorisierungscode.", "La respuesta del navegador no contiene un código de autorización.")
                .to_string()
        })?
        .to_string();

    on_step(LoginStep::ExchangingCode);
    let body = call(
        "POST",
        &format!("{}/api/desktop/oauth/token", base),
        None,
        Some(&json!({
            "grant_type": "authorization_code",
            "code": code,
            "redirect_uri": redirect_uri,
            "client_id": "penelope-desktop",
            "code_verifier": verifier,
        })),
    )
    .map_err(|e| explain(&e))?;

    let token = s(&body, "access_token");
    let session = parse_account_session(&body, base);
    persist_account_login(penelope_home, key_path, ctx, base, token, &session, use_auth_store)?;
    on_step(LoginStep::Verified(session.clone()));
    Ok(session)
}

/// Interactive OAuth 2.0 PKCE S256 browser loopback sign-in for a Laertes account.
pub fn login_oauth(
    ctx: &mut Ctx,
    override_site: Option<&str>,
    timeout: std::time::Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    on_step: impl FnMut(LoginStep),
) -> Result<AccountSession, String> {
    let base = check_url(&site_url(ctx, override_site))?;
    let home = crate::platform::penelope_home();
    let kpath = key_file();
    login_oauth_with(&home, &kpath, ctx, &base, timeout, cancel, true, &crate::mcpauth::open_browser, on_step)
}

fn device_poll_loop(
    base: &str,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut on_prompt: impl FnMut(&str, &str),
    mut on_tick: impl FnMut(),
) -> Result<(String, AccountSession), String> {
    let started = call(
        "POST",
        &format!("{}/api/desktop/device/code", base),
        None,
        Some(&json!({"client_id": "penelope-desktop", "client_name": client_host_label()})),
    )
    .map_err(|e| explain(&e))?;
    let device_code = s(&started, "device_code");
    let user_code = s(&started, "user_code");
    let verify_uri = s(&started, "verification_uri");
    if device_code.is_empty() || user_code.is_empty() || verify_uri.is_empty() {
        return Err("the server sent an incomplete device authorization response".to_string());
    }
    let mut interval = started["interval"].as_u64().unwrap_or(5).max(1);
    let expires_in = started["expires_in"].as_u64().unwrap_or(600).max(30);
    on_prompt(verify_uri, user_code);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(expires_in);
    loop {
        if cancel.map(|c| c.load(std::sync::atomic::Ordering::SeqCst)).unwrap_or(false) {
            return Err("the login was stopped".to_string());
        }
        if std::time::Instant::now() >= deadline {
            return Err("device code expired — run `penelope login laertes --device` again".to_string());
        }
        let step = std::time::Duration::from_millis(200);
        let wait_until = std::time::Instant::now() + std::time::Duration::from_secs(interval);
        while std::time::Instant::now() < wait_until {
            if cancel.map(|c| c.load(std::sync::atomic::Ordering::SeqCst)).unwrap_or(false) {
                return Err("the login was stopped".to_string());
            }
            on_tick();
            std::thread::sleep(step);
        }
        let poll = crate::net::agent(15)
            .post(&format!("{}/api/desktop/device/token", base))
            .set("Accept", "application/json")
            .send_json(json!({
                "device_code": device_code,
                "client_id": "penelope-desktop",
                "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
            }));
        match poll {
            Ok(resp) => {
                let body = resp.into_json::<Value>().unwrap_or(Value::Null);
                let token = s(&body, "access_token");
                if !valid_customer_token(token) {
                    return Err("server returned an invalid desktop access token".to_string());
                }
                return Ok((token.to_string(), parse_account_session(&body, base)));
            }
            Err(ureq::Error::Status(_, resp)) => {
                let body = resp.into_json::<Value>().unwrap_or(Value::Null);
                match s(&body, "error") {
                    "authorization_pending" => continue,
                    "slow_down" => {
                        interval = body["interval"].as_u64().unwrap_or(interval + 5).max(interval + 1).min(30);
                        continue;
                    }
                    "access_denied" => return Err("device login denied on website".to_string()),
                    "expired_token" => return Err("device code expired — run `penelope login laertes --device` again".to_string()),
                    other => {
                        let desc = s(&body, "error_description");
                        return Err(if desc.is_empty() { format!("device login failed ({})", other) } else { desc.to_string() });
                    }
                }
            }
            Err(e) => return Err(format!("device token poll failed: {}", e)),
        }
    }
}

/// Interactive RFC 8628 device-code sign-in for SSH/headless sessions or explicit website onboarding.
pub fn login_device_account(
    ctx: &mut Ctx,
    override_site: Option<&str>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    on_prompt: impl FnMut(&str, &str),
    on_tick: impl FnMut(),
) -> Result<AccountSession, String> {
    let base = check_url(&site_url(ctx, override_site))?;
    let (token, session) = device_poll_loop(&base, cancel, on_prompt, on_tick)?;
    persist_account_login(&crate::platform::penelope_home(), &key_file(), ctx, &base, &token, &session, true)?;
    Ok(session)
}

/// RFC 8628 browser device-code login (`POST /api/desktop/device/code` -> poll `/api/desktop/device/token`).
pub fn login_device(ctx: &Ctx) -> Result<String, String> {
    require_server()?;
    let base = base_url()?;
    let (token, session) = device_poll_loop(
        &base,
        None,
        |verify_uri, user_code| {
            eprintln!("Open in your browser: {}\nEnter device code: {}", verify_uri, user_code);
        },
        || {},
    )?;
    let path = key_file();
    write_key_file(&path, &token)?;
    Ok(format!("logged in as {} ({}) · saved to {}\n", session.label(crate::i18n::of(&ctx.cfg)), mask(&token), path.display()))
}

fn verify_token_at(base: &str, token: &str) -> Result<AccountSession, String> {
    if !valid_customer_token(token) {
        return Err(pick(
            crate::i18n::current(),
            "the stored token has no valid format (lae_... or pen_desk_...)",
            "gespeicherter Token hat kein gültiges Format (lae_... oder pen_desk_...)",
            "el token guardado no tiene un formato válido (lae_... o pen_desk_...)",
        )
        .to_string());
    }
    let body = if valid_desktop_token(token) {
        call("GET", &format!("{}/api/desktop/me", base), Some(token), None).map_err(|e| explain(&e))?
    } else {
        get(base, "/cloud", Some(token))?
    };
    Ok(parse_account_session(&body, base))
}

/// Verifies the stored Laertes token (`cloud.json`, env, or `auth::get("laertes")`) against the backend.
pub fn verify_laertes_token(ctx: &Ctx) -> Result<AccountSession, String> {
    let token = customer_token()
        .ok_or_else(|| {
            pick(
                crate::i18n::of(&ctx.cfg),
                "no Laertes token stored. Run `penelope login laertes`",
                "kein Laertes-Token gespeichert. `penelope login laertes` ausführen",
                "no hay ningún token de Laertes guardado. Ejecuta `penelope login laertes`",
            )
            .to_string()
        })?;
    let base = check_url(&site_url(ctx, None))?;
    verify_token_at(&base, &token)
}

/// Signs out of the interactive Laertes account, revoking any desktop token and clearing local onboarding state.
pub fn logout_account(ctx: &mut Ctx) -> Result<String, String> {
    let base = site_url(ctx, None);
    let path = key_file();
    let token = read_key_file(&path).or_else(|| {
        let t = crate::auth::get("laertes").trim().to_string();
        (!t.is_empty()).then_some(t)
    });
    let remote_note = token.as_deref().map(|t| revoke_remote_if_desktop(&base, t)).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    let _ = crate::auth::remove("laertes");
    let _ = save_onboarding_at(&crate::platform::penelope_home(), ctx, "", "", "", "", &base);
    Ok(format!("laertes: {}{}\n", pick(crate::i18n::of(&ctx.cfg), "signed out", "Konto abgemeldet", "sesión cerrada"), remote_note))
}

/// `show_email` is the explicit switch `--email`; without it only the profile name is printed.
pub fn whoami(ctx: &Ctx, show_email: bool) -> Result<String, String> {
    require_server()?;
    let (base, key) = (base_url()?, need_key()?);
    let session = verify_token_at(&base, &key)?;
    let kind = if valid_desktop_token(&key) { "token" } else { "key" };
    let who = if show_email { session.email.clone() } else { session.label(crate::i18n::of(&ctx.cfg)) };
    Ok(format!("account {} · plan {} · {} {} · {}\n", who, session.plan, kind, mask(&key), base))
}

pub fn logout() -> Result<String, String> {
    require_server()?;
    let path = key_file();
    let mut remote_note = String::new();
    if let Some(key) = read_key_file(&path) {
        if let Ok(base) = base_url() {
            remote_note = revoke_remote_if_desktop(&base, &key);
        }
    }
    let _ = crate::auth::remove("laertes");
    crate::release::forget();
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(format!("key file {} deleted{}\n", path.display(), remote_note)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok("no key file. Nothing to delete.\n".to_string()),
        Err(e) => Err(format!("cannot delete {}: {}", path.display(), e)),
    }
}

pub fn status(_ctx: &Ctx) -> Result<String, String> {
    require_server()?;
    let (base, key) = (base_url()?, need_key()?);
    let mut text = status_text(&base, &key, &get(&base, "/cloud", Some(&key))?);
    text.push_str(&quota_block());
    Ok(text)
}

pub fn plans(_ctx: &Ctx) -> Result<String, String> {
    require_server()?;
    let base = base_url()?;
    Ok(plans_text(&base, &get(&base, "/plans", None)?))
}

pub fn factories(_ctx: &Ctx) -> Result<String, String> {
    require_server()?;
    let (base, key) = (base_url()?, need_key()?);
    let v = get(&base, "/cloud/factories", Some(&key))?;
    let list = v["factories"].as_array().cloned().unwrap_or_default();
    if list.is_empty() { return Ok("no hosted factory yet. Start one with: penelope factory new NAME --cloud --every 3h --goal \"...\"\n".to_string()); }
    Ok(format!("Hosted factories ({})\n\n{}", list.len(), factory_rows(&list)))
}

fn valid_cloud_resource_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('?')
        && !name.contains('#')
        && !name.chars().any(char::is_whitespace)
}

/// `stop`, `start` or `rm` of one hosted factory.
pub fn factory_verb(_ctx: &Ctx, verb: &str, name: &str) -> Result<String, String> {
    require_server()?;
    if !valid_cloud_resource_name(name) {
        return Err(format!("usage: penelope cloud factory {} NAME", verb));
    }
    let (base, key) = (base_url()?, need_key()?);
    let url = format!("{}/api/v1/cloud/factories/{}", base, name);
    let (method, url, done) = match verb {
        "stop" => ("POST", format!("{}/stop", url), "stop requested"),
        "start" => ("POST", format!("{}/start", url), "start requested"),
        "rm" | "delete" => ("DELETE", url, "delete requested"),
        other => return Err(format!("unknown cloud factory command {}. The commands are stop, start and rm.", other)),
    };
    call(method, &url, Some(&key), None).map_err(|e| explain(&e))?;
    Ok(format!("hosted factory {}: {}. The server agent applies it on its next poll.\n", name, done))
}

/// The JSON body of a hosted factory. Exactly one schedule, normalized by the same functions as a local factory.
#[allow(clippy::too_many_arguments)]
fn new_body(name: &str, profile: &str, every: Option<&str>, at: Option<&str>, cron: Option<&str>, goal: &str) -> Result<Value, String> {
    let name = name.trim();
    if !factories::valid_name(name) {
        return Err("NOT created. A factory name is 1 to 32 lower case letters, digits, _ or -, starting with a letter.".to_string());
    }
    let goal = factories::one_line(goal);
    if goal.is_empty() { return Err("NOT created. --goal says what each run does.".to_string()); }
    fn blank(o: Option<&str>) -> Option<&str> { o.map(str::trim).filter(|t| !t.is_empty()) }
    let (every, at, cron) = (blank(every), blank(at), blank(cron));
    if [every.is_some(), at.is_some(), cron.is_some()].iter().filter(|x| **x).count() != 1 {
        return Err("NOT created. give one of --every 3h, --at HH:MM or --cron \"MIN HOUR DOM MON DOW\".".to_string());
    }
    let mut body = json!({"name": name, "goal": goal});
    if !profile.trim().is_empty() { body["profile"] = json!(profile.trim()); }
    if let Some(e) = every { body["every"] = json!(factories::normalize_every(e)?); }
    if let Some(a) = at { body["at"] = json!(factories::normalize_at(a)?); }
    if let Some(c) = cron { body["cron"] = json!(factories::normalize_cron(c).map_err(|e| format!("NOT created. {}", e))?); }
    Ok(body)
}

fn create_remote(base: &str, key: &str, body: &Value) -> Result<String, String> {
    let url = format!("{}/api/v1/cloud/factories", base);
    match call("POST", &url, Some(key), Some(body)) {
        Ok(f) => Ok(format!("hosted factory {} created. {}\nThe server agent starts its timer on its next poll (`penelope cloud factories` shows the state).\n",
                            s(&f, "name"), schedule_of(&f))),
        Err(e) if e.status == 402 => Err(format!("NOT created. {} Hosted plans: `penelope cloud plans` or {}.", e.text, PRICING_URL)),
        Err(e) => Err(format!("NOT created. {}", explain(&e))),
    }
}

/// `penelope factory new NAME --cloud ...`: posts the factory to the backend instead of writing a local timer.
#[allow(clippy::too_many_arguments)]
pub fn new_factory(_ctx: &Ctx, name: &str, profile: &str, every: Option<&str>, at: Option<&str>, cron: Option<&str>, goal: &str, dry: bool) -> Result<String, String> {
    require_server()?;
    let body = new_body(name, profile, every, at, cron, goal)?;
    if dry {
        return Ok(format!("Dry run · nothing sent. Would POST to {}/api/v1/cloud/factories:\n{}\n", base_url()?, serde_json::to_string_pretty(&body).unwrap()));
    }
    create_remote(&base_url()?, &need_key()?, &body)
}

pub fn agents_list(_ctx: &Ctx) -> Result<String, String> {
    require_server()?;
    let v = get(&base_url()?, "/cloud/agents", Some(&need_key()?))?;
    let list = v["agents"].as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        return Ok("no hosted agents yet. `penelope cloud agent-new NAME [--desktop] [--email E]` creates one.\n".to_string());
    }
    let mut out = String::new();
    for a in list {
        out.push_str(&format!(
            "${}  role={}  state={}  desktop={}  privacy={}  email={}\n",
            a["name"].as_str().unwrap_or("?"),
            a["role"].as_str().unwrap_or("orchestrator"),
            a["state"].as_str().unwrap_or("pending"),
            if a["virtual_desktop"].as_bool().unwrap_or(false) { "on" } else { "off" },
            if a["privacy_shield"].as_bool().unwrap_or(true) { "pii+safety" } else { "off" },
            a["email"].as_str().unwrap_or("-"),
        ));
    }
    Ok(out)
}

pub fn agent_create(_ctx: &Ctx, name: &str, role: &str, desktop: bool, email: &str) -> Result<String, String> {
    require_server()?;
    let body = json!({
        "name": name, "role": role, "virtual_desktop": desktop, "email": email,
        "privacy_shield": true, "pii_redaction": true, "safety_gate": "strict",
    });
    let v = call("POST", &format!("{}/api/v1/cloud/agents", base_url()?), Some(&need_key()?), Some(&body)).map_err(|e| explain(&e))?;
    Ok(format!("hosted agent ${} queued (desktop={}, privacy=pii+safety, state={})\n",
        v["name"].as_str().unwrap_or(name),
        if v["virtual_desktop"].as_bool().unwrap_or(desktop) { "on" } else { "off" },
        v["state"].as_str().unwrap_or("pending")))
}

pub fn agent_verb(_ctx: &Ctx, verb: &str, name: &str) -> Result<String, String> {
    require_server()?;
    if !valid_cloud_resource_name(name) {
        return Err("usage: penelope cloud agent-stop|agent-start|agent-rm NAME".to_string());
    }
    let (method, path) = match verb {
        "stop" => ("POST", format!("/api/v1/cloud/agents/{}/stop", name)),
        "start" => ("POST", format!("/api/v1/cloud/agents/{}/start", name)),
        "rm" | "delete" => ("DELETE", format!("/api/v1/cloud/agents/{}", name)),
        _ => return Err("usage: penelope cloud agent-stop|agent-start|agent-rm NAME".to_string()),
    };
    let v = call(method, &format!("{}{}", base_url()?, path), Some(&need_key()?), None).map_err(|e| explain(&e))?;
    Ok(format!("hosted agent ${}: desired={}\n", v["name"].as_str().unwrap_or(name), v["desired"].as_str().unwrap_or(verb)))
}

pub fn apps_list(_ctx: &Ctx) -> Result<String, String> {
    require_server()?;
    let v = get(&base_url()?, "/cloud/apps", Some(&need_key()?))?;
    let list = v["apps"].as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        return Ok("no hosted apps yet. `penelope cloud app-deploy NAME --source URL_OR_DIR` deploys one.\n".to_string());
    }
    let mut out = String::new();
    for a in list {
        out.push_str(&format!(
            "{}  state={}  source={}  url={}\n",
            a["name"].as_str().unwrap_or("?"),
            a["state"].as_str().unwrap_or("pending"),
            a["source"].as_str().unwrap_or("-"),
            a["app_url"].as_str().unwrap_or("-"),
        ));
    }
    Ok(out)
}

pub fn app_deploy(_ctx: &Ctx, name: &str, source: &str) -> Result<String, String> {
    require_server()?;
    let body = json!({"name": name, "source": source, "entry": "index.html"});
    let v = call("POST", &format!("{}/api/v1/cloud/apps", base_url()?), Some(&need_key()?), Some(&body)).map_err(|e| explain(&e))?;
    Ok(format!("hosted app {} queued (state={})\n", v["name"].as_str().unwrap_or(name), v["state"].as_str().unwrap_or("pending")))
}

pub fn app_verb(_ctx: &Ctx, verb: &str, name: &str) -> Result<String, String> {
    require_server()?;
    if !valid_cloud_resource_name(name) {
        return Err("usage: penelope cloud app-stop|app-start|app-rm NAME".to_string());
    }
    let (method, path) = match verb {
        "stop" => ("POST", format!("/api/v1/cloud/apps/{}/stop", name)),
        "start" => ("POST", format!("/api/v1/cloud/apps/{}/start", name)),
        "rm" | "delete" => ("DELETE", format!("/api/v1/cloud/apps/{}", name)),
        _ => return Err("usage: penelope cloud app-stop|app-start|app-rm NAME".to_string()),
    };
    let v = call(method, &format!("{}{}", base_url()?, path), Some(&need_key()?), None).map_err(|e| explain(&e))?;
    Ok(format!("hosted app {}: desired={}\n", v["name"].as_str().unwrap_or(name), v["desired"].as_str().unwrap_or(verb)))
}

pub fn help_text() -> String {
    format!("Laertes cloud: hosted factories, agents (with virtual desktop + PII/Privacy shield) and apps\n\n\
     Every command below answers \"Laertes servers are not active yet\" until laertes_server.enabled is true (default false).\n\n\
     penelope cloud login                  read a key lae_... from stdin, check it and save it (0600)\n\
     penelope cloud logout                 delete the saved key\n\
     penelope cloud status                 plan, tokens of the month, instances, factories, agents and apps\n\
     penelope cloud plans                  the hosted plans and prices\n\
     penelope cloud factories              the hosted factories with state, runs and last run\n\
     penelope cloud factory stop|start|rm NAME\n\
     penelope cloud agents                 list hosted cloud agents (desktop + PII/Privacy shield)\n\
     penelope cloud agent-new NAME [--role R] [--desktop] [--email E]\n\
     penelope cloud agent-stop|agent-start|agent-rm NAME\n\
     penelope cloud apps                   list hosted cloud apps\n\
     penelope cloud app-deploy NAME [--source URL_OR_DIR]\n\
     penelope cloud app-stop|app-start|app-rm NAME\n\
     penelope factory new NAME --cloud (--every 3h | --at HH:MM | --cron \"MIN HOUR DOM MON DOW\") --goal TEXT [--profile P]\n\
                                           create a hosted factory; the server agent starts its timer\n\
     penelope cloud agent [--once]         on the hosted server: poll the backend and run factories/agents/apps\n\n\
     LAERTES_API_KEY overrides the saved key, LAERTES_API the address (else ~/.config/penelope/cloud.json, default {}),\n\
     LAERTES_AGENT_TOKEN is the token of the server agent. In the interface: /cloud status|plans|factories|agents|apps ...\n", DEFAULT_URL)
}

pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    let verb = args.first().map(String::as_str).unwrap_or("help");
    if !matches!(verb, "" | "help" | "--help" | "-h") { require_server()?; }          // the help text stays local
    match verb {
        "" | "help" | "--help" | "-h" => Ok(help_text()),
        "login" => if rest.contains(&"--device") { login_device(ctx) } else { login(ctx) },
        "device-login" => login_device(ctx),
        "whoami" => whoami(ctx, rest.contains(&"--email")),
        "logout" => logout(),
        "status" => status(ctx),
        "plans" => plans(ctx),
        "factories" => factories(ctx),
        "factory" => match rest.as_slice() {
            [verb, name] => factory_verb(ctx, verb, name),
            _ => Err("usage: penelope cloud factory stop|start|rm NAME".to_string()),
        },
        "agents" => agents_list(ctx),
        "agent-new" => {
            let name = rest.first().copied().unwrap_or("");
            if name.is_empty() { return Err("usage: penelope cloud agent-new NAME [--role R] [--desktop] [--email E]".to_string()); }
            let desktop = rest.contains(&"--desktop");
            let role = rest.iter().position(|a| *a == "--role").and_then(|i| rest.get(i + 1)).copied().unwrap_or("orchestrator");
            let email = rest.iter().position(|a| *a == "--email").and_then(|i| rest.get(i + 1)).copied().unwrap_or("");
            agent_create(ctx, name, role, desktop, email)
        }
        "agent-stop" => match rest.as_slice() { [name] => agent_verb(ctx, "stop", name), _ => Err("usage: penelope cloud agent-stop NAME".to_string()) },
        "agent-start" => match rest.as_slice() { [name] => agent_verb(ctx, "start", name), _ => Err("usage: penelope cloud agent-start NAME".to_string()) },
        "agent-rm" => match rest.as_slice() { [name] => agent_verb(ctx, "rm", name), _ => Err("usage: penelope cloud agent-rm NAME".to_string()) },
        "apps" => apps_list(ctx),
        "app-deploy" => {
            let name = rest.first().copied().unwrap_or("");
            if name.is_empty() { return Err("usage: penelope cloud app-deploy NAME [--source URL_OR_DIR]".to_string()); }
            let source = rest.iter().position(|a| *a == "--source").and_then(|i| rest.get(i + 1)).copied().unwrap_or("");
            app_deploy(ctx, name, source)
        }
        "app-stop" => match rest.as_slice() { [name] => app_verb(ctx, "stop", name), _ => Err("usage: penelope cloud app-stop NAME".to_string()) },
        "app-start" => match rest.as_slice() { [name] => app_verb(ctx, "start", name), _ => Err("usage: penelope cloud app-start NAME".to_string()) },
        "app-rm" => match rest.as_slice() { [name] => app_verb(ctx, "rm", name), _ => Err("usage: penelope cloud app-rm NAME".to_string()) },
        "agent" => agent(ctx, rest.contains(&"--once")),
        other => Err(format!("unknown cloud command {}. The commands are login, logout, status, plans, factories, factory, agents, agent-new, apps, app-deploy and agent.", other)),
    }
}

/// `/cloud` in the interface: the verbs of the command line, except login and the agent.
pub fn slash(ctx: &Ctx, rest: &str) -> Result<String, String> {
    let args: Vec<String> = rest.split_whitespace().map(str::to_string).collect();
    match args.first().map(String::as_str) {
        Some("login") => Ok("The key is typed outside the chat. Run `penelope cloud login` in a terminal.\n".to_string()),
        Some("agent") => Ok("The agent runs on the hosted server: `penelope cloud agent` there, not in the interface.\n".to_string()),
        _ => cli(ctx, &args),
    }
}

// ---------------------------------------------------------------- the agent on the hosted server

fn owned_path(ctx: &Ctx) -> PathBuf {
    ctx.root.join("cloud-agent.json")
}

fn load_owned(ctx: &Ctx) -> Vec<String> {
    std::fs::read_to_string(owned_path(ctx)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["names"].as_array().map(|a| a.iter().filter_map(|n| n.as_str().map(str::to_string)).collect())).unwrap_or_default()
}

fn save_owned(ctx: &Ctx, names: &[String]) -> Result<(), String> {
    let _ = std::fs::create_dir_all(&ctx.root);
    let mut names = names.to_vec();
    names.sort();
    names.dedup();
    std::fs::write(owned_path(ctx), serde_json::to_string_pretty(&json!({"names": names})).unwrap())
        .map_err(|e| format!("cannot write {}: {}", owned_path(ctx).display(), e))
}

/// The wanted schedule of a remote factory, normalized like a local one: (every, at, cron).
type Schedule = (Option<String>, Option<String>, Option<String>);

fn remote_schedule(r: &Value) -> Result<Schedule, String> {
    let pick = |k: &str| r[k].as_str().map(str::trim).filter(|t| !t.is_empty());
    let every = pick("every").map(factories::normalize_every).transpose()?;
    let at = pick("at").map(factories::normalize_at).transpose()?;
    let cron = pick("cron").map(factories::normalize_cron).transpose()?;
    if [every.is_some(), at.is_some(), cron.is_some()].iter().filter(|x| **x).count() != 1 {
        return Err("the schedule needs exactly one of every, at and cron".to_string());
    }
    Ok((every, at, cron))
}

/// True when the local factory is not what the backend wants: goal, base profile or schedule differ.
fn changed(local: &factories::Factory, goal: &str, profile: &str, schedule: &Schedule) -> bool {
    local.goal != goal || local.base != profile || (local.every.clone(), local.at.clone(), local.cron.clone()) != *schedule
}

fn apply_one(ctx: &Ctx, owned: &mut Vec<String>, r: &Value, name: &str) -> Result<&'static str, String> {
    if !factories::valid_name(name) {
        return Err(format!("the name {:?} is not a factory name (lower case letters, digits, _ or -, at most 32)", name));
    }
    let local = factories::load(ctx)?.into_iter().find(|f| f.name == name);
    let mine = owned.iter().any(|n| n == name);
    if local.is_some() && !mine {
        return Err("a local factory with this name exists. This agent did not create it. Rename the hosted factory or remove the local one.".to_string());
    }
    match s(r, "desired") {
        "deleted" => {
            if local.is_some() { factories::remove(ctx, name)?; }
            owned.retain(|n| n != name);
            Ok("removed")
        }
        "stopped" => {
            if let Some(f) = &local {
                if f.armed || !f.installed.is_empty() { factories::stop(ctx, name)?; }
            }
            Ok("stopped")
        }
        _ => {
            let goal = factories::one_line(s(r, "goal"));
            if goal.is_empty() { return Err("the factory has no goal".to_string()); }
            let profile = Some(s(r, "profile").trim()).filter(|p| !p.is_empty()).unwrap_or(DEFAULT_PROFILE);
            let schedule = remote_schedule(r)?;
            let mut keep = false;
            if let Some(f) = &local {
                if changed(f, &goal, profile, &schedule) { factories::remove(ctx, name)?; } else { keep = true; }
            }
            if !keep {
                factories::new_factory(ctx, name, profile, schedule.0.as_deref(), schedule.1.as_deref(), schedule.2.as_deref(), &goal, false, false)?;
                owned.push(name.to_string());
                save_owned(ctx, owned)?;
            }
            let armed = factories::load(ctx)?.into_iter().find(|f| f.name == name).map(|f| f.armed).unwrap_or(false);
            if !armed { factories::install(ctx, name, false, true)?; }
            Ok("armed")
        }
    }
}

/// Applies every factory the backend wants and returns the report entries. A factory that fails is reported with
/// state `failed` and the error text; the others still run.
pub fn apply(ctx: &Ctx, remote: &[Value]) -> Vec<Value> {
    let mut owned = load_owned(ctx);
    let mut results: Vec<(String, Result<&'static str, String>)> = Vec::with_capacity(remote.len());
    for r in remote {
        let name = s(r, "name").trim().to_string();
        let result = apply_one(ctx, &mut owned, r, &name);
        results.push((name, result));
    }
    let loaded: std::collections::HashMap<String, factories::Factory> = factories::load(ctx)
        .unwrap_or_default()
        .into_iter()
        .map(|f| (f.name.clone(), f))
        .collect();
    let mut report = Vec::with_capacity(results.len());
    for (name, result) in results {
        let local = loaded.get(&name);
        let (state, message) = match &result {
            Ok(state) => (*state, local.map(|f| f.last_result.clone()).unwrap_or_default()),
            Err(e) => ("failed", e.clone()),
        };
        let (runs, last_run) = local.map(|f| (f.runs, f.last_run)).unwrap_or((0, 0));
        report.push(json!({"name": name, "state": state, "message": message, "runs": runs,
                           "last_run": if last_run > 0 { json!(last_run) } else { Value::Null }}));
    }
    remove_orphans(ctx, &mut owned, remote);
    let _ = save_owned(ctx, &owned);
    report
}

/// A factory the agent created and the sync no longer lists is removed: the backend dropped it (for example with its
/// account), and nothing else would ever stop its timer. A name the agent did not create is never touched. A removal
/// that fails keeps the name in the list, so the next round tries again.
fn remove_orphans(ctx: &Ctx, owned: &mut Vec<String>, remote: &[Value]) {
    let listed: Vec<String> = remote.iter().map(|r| s(r, "name").trim().to_string()).collect();
    let gone: Vec<String> = owned.iter().filter(|n| !listed.contains(n)).cloned().collect();
    for name in gone {
        let exists = factories::load(ctx).map(|all| all.iter().any(|f| f.name == name)).unwrap_or(false);
        if exists {
            if let Err(e) = factories::remove(ctx, &name) {
                log(&format!("{} is no longer wanted, but removing it failed: {}", name, e));
                continue;
            }
            log(&format!("{} is no longer listed by the backend: removed", name));
        }
        owned.retain(|n| *n != name);
    }
}

fn log(line: &str) {
    eprintln!("penelope cloud agent: {}", line);
}

/// Keeps the plan of the last sync in `cloud-state.json`, so the agent rows can show Premium and the plan name.
fn save_cloud_state(ctx: &Ctx, plan: &Value) {
    let seen = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut state = json!({"synced_at": seen});
    if plan.is_object() { state["plan"] = json!({"name": s(plan, "name"), "slug": s(plan, "slug"), "kind": s(plan, "kind"), "paid": plan["paid"]}); }
    let _ = std::fs::create_dir_all(&ctx.root);
    let _ = std::fs::write(ctx.root.join("cloud-state.json"), state.to_string());
}

/// Applies hosted cloud agents from `/api/v1/cloud/agent/sync` into `.penelope/agents.json` with `hosted` policy.
pub fn apply_agents(ctx: &Ctx, remote: &[Value]) -> Vec<Value> {
    let mut report = Vec::with_capacity(remote.len());
    let res = crate::agents::sync_remote_agents(ctx, remote);
    match res {
        Ok((_, removed, desktops)) => {
            for name in removed {
                crate::teams::forget_agent(ctx, &name);
            }
            for name in desktops {
                let desk_dir = ctx.root.join("agents").join("desktops").join(&name);
                let _ = std::fs::create_dir_all(desk_dir.join("profile"));
                let _ = std::fs::create_dir_all(desk_dir.join("screenshots"));
            }
            for a in remote {
                let name = s(a, "name").trim().to_lowercase();
                if name.is_empty() {
                    report.push(json!({"name": "", "state": "failed", "message": "empty agent name"}));
                    continue;
                }
                let desired = s(a, "desired");
                let state = match desired {
                    "deleted" => "removed",
                    "stopped" => "stopped",
                    _ => "running",
                };
                report.push(json!({"name": name, "state": state, "message": ""}));
            }
        }
        Err(e) => {
            for a in remote {
                let name = s(a, "name").trim().to_lowercase();
                report.push(json!({"name": name, "state": "failed", "message": e}));
            }
        }
    }
    report
}

/// Applies hosted cloud apps from `/api/v1/cloud/agent/sync` into `.penelope/apps/<name>/`.
pub fn apply_apps(ctx: &Ctx, remote: &[Value]) -> Vec<Value> {
    let apps_dir = crate::apps::apps_dir(ctx);
    let mut report = Vec::with_capacity(remote.len());
    for app in remote {
        let name = s(app, "name").trim().to_lowercase();
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
            report.push(json!({"name": name, "state": "failed", "message": "invalid app name"}));
            continue;
        }
        let dir = apps_dir.join(&name);
        let desired = s(app, "desired");
        if desired == "deleted" {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => report.push(json!({"name": name, "state": "removed", "message": ""})),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    report.push(json!({"name": name, "state": "removed", "message": ""}));
                }
                Err(e) => {
                    report.push(json!({"name": name, "state": "failed", "message": e.to_string()}));
                }
            }
            continue;
        }
        if desired == "running" {
            if let Err(e) = std::fs::create_dir_all(&dir) {
                report.push(json!({"name": name, "state": "failed", "message": e.to_string()}));
                continue;
            }
            let meta = json!({
                "name": name,
                "source": s(app, "source"),
                "entry": if s(app, "entry").is_empty() { "index.html" } else { s(app, "entry") },
                "hosted": true,
            });
            match std::fs::write(dir.join(".penelope-hosted.json"), serde_json::to_string_pretty(&meta).unwrap()) {
                Ok(()) => report.push(json!({"name": name, "state": "running", "message": ""})),
                Err(e) => report.push(json!({"name": name, "state": "failed", "message": e.to_string()})),
            }
        } else {
            let state = if desired.is_empty() { "stopped" } else { desired };
            report.push(json!({"name": name, "state": state, "message": ""}));
        }
    }
    report
}

/// One round: sync, apply, report. Returns the poll interval the backend asked for and the number of accepted entries.
fn round(ctx: &Ctx, base: &str, token: &str) -> Result<(u64, u64), String> {
    let sync = get(base, "/cloud/agent/sync", Some(token))?;
    let poll = number(&sync["poll_seconds"]).unwrap_or(DEFAULT_POLL).clamp(MIN_POLL, MAX_POLL);
    // An answer without the list is no answer: an empty default would make every factory an orphan.
    let remote = sync["factories"].as_array().cloned().ok_or_else(|| "the sync answer has no factories list".to_string())?;
    let entries = apply(ctx, &remote);
    save_cloud_state(ctx, &sync["plan"]);
    let agent_entries = sync["agents"]
        .as_array()
        .map(|remote_agents| {
            let res = apply_agents(ctx, remote_agents);
            if !res.is_empty() {
                log(&format!("synced {} hosted agent(s)", res.len()));
            }
            res
        })
        .unwrap_or_default();
    let app_entries = sync["apps"]
        .as_array()
        .map(|remote_apps| {
            let res = apply_apps(ctx, remote_apps);
            if !res.is_empty() {
                log(&format!("synced {} hosted app(s)", res.len()));
            }
            res
        })
        .unwrap_or_default();
    for e in entries.iter().filter(|e| e["state"] == "failed") {
        log(&format!("{} failed: {}", s(e, "name"), s(e, "message")));
    }
    let body = json!({
        "client_version": env!("CARGO_PKG_VERSION"),
        "factories": entries,
        "agents": agent_entries,
        "apps": app_entries,
    });
    let reply = call("POST", &format!("{}/api/v1/cloud/agent/report", base), Some(token), Some(&body)).map_err(|e| explain(&e))?;
    Ok((poll, number(&reply["accepted"]).unwrap_or(0)))
}

/// The loop of `penelope cloud agent`. `once` does one round and returns; without it the loop never ends, and a
/// network error costs one round only.
pub fn agent(ctx: &Ctx, once: bool) -> Result<String, String> {
    require_server()?;
    let token = std::env::var("LAERTES_AGENT_TOKEN").unwrap_or_default().trim().to_string();
    if !valid_agent_token(&token) {
        return Err("LAERTES_AGENT_TOKEN is missing or is not an agent token (lai_ and 40 letters or digits).".to_string());
    }
    let base = base_url()?;
    let mut ctx = ctx.clone();
    match ensure_gateway(&mut ctx) {
        Ok(slots) if !slots.is_empty() => log(&format!("{} now use the Laertes model gateway", slots.join(", "))),
        Ok(_) => {}
        Err(e) => log(&format!("could not point the models at the gateway: {}", e)),
    }
    let ctx = &ctx;
    // The push stream wakes the loop at once; the poll interval stays as the net under it.
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    if !once && std::env::var("LAERTES_NO_STREAM").is_err() {
        let (b, t) = (base.clone(), token.clone());
        std::thread::spawn(move || stream_loop(&b, &t, tx));
    }
    loop {
        let poll = match round(ctx, &base, &token) {
            Ok((poll, accepted)) => {
                if once { return Ok(format!("agent round done: {} reports accepted\n", accepted)); }
                log(&format!("round done, {} reports accepted, next in {}s", accepted, poll));
                poll
            }
            Err(e) => {
                if once { return Err(e); }
                log(&format!("round failed: {}. Trying again in {}s.", e, DEFAULT_POLL));
                DEFAULT_POLL
            }
        };
        if wait_for_wake(&rx, std::time::Duration::from_secs(poll)) { log("push event, syncing now"); }
    }
}

/// Waits `poll` for a wake from the stream. Returns true on a wake, false on the timeout. Wakes that piled up during a
/// round count as one.
fn wait_for_wake(rx: &std::sync::mpsc::Receiver<()>, poll: std::time::Duration) -> bool {
    match rx.recv_timeout(poll) {
        Ok(()) => { while rx.try_recv().is_ok() {} true }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => false,
        // The stream thread is gone: poll alone from here on.
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => { std::thread::sleep(poll); false }
    }
}

/// Silence on the stream socket that ends it. The backend pings every 25 s.
const STREAM_SILENCE: u64 = 45;

/// One event block of the stream: the `id:` and `event:` lines. `event` is empty for a block without one (hello, ping).
#[derive(Debug, Default, PartialEq)]
struct SseBlock { id: Option<u64>, event: String }

fn sse_line(block: &mut SseBlock, line: &str) {
    if let Some(v) = line.strip_prefix("id:") { block.id = v.trim().parse().ok(); }
    else if let Some(v) = line.strip_prefix("event:") { block.event = v.trim().to_string(); }
}

/// Events that mean "sync now".
fn wakes(event: &str) -> bool { event == "sync" || event == "message" }

/// Reads the stream once, until the backend closes it (its 25 s window) or the socket fails. `last` is the newest id
/// seen; it is sent as `Last-Event-ID` so a reconnect misses nothing. `wake` runs once per sync or message event.
fn stream_once(base: &str, token: &str, last: &mut u64, wake: &mut dyn FnMut()) -> Result<(), String> {
    let mut request = crate::net::agent_stream(STREAM_SILENCE).get(&format!("{}/api/v1/cloud/events", base))
        .set("Authorization", &format!("Bearer {}", token)).set("Accept", "text/event-stream");
    if *last > 0 { request = request.set("Last-Event-ID", &last.to_string()); }
    let response = request.call().map_err(|e| match e {
        ureq::Error::Status(code, _) => format!("the event stream answered {}", code),
        other => format!("cannot reach the event stream: {}", other),
    })?;
    let mut reader = std::io::BufReader::new(response.into_reader());
    let mut block = SseBlock::default();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| format!("the event stream broke: {}", e))?;
        if n == 0 { return Ok(()); }
        let text = line.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            if let Some(id) = block.id { if id > *last { *last = id; } }
            if wakes(&block.event) { wake(); }
            block = SseBlock::default();
        } else {
            sse_line(&mut block, text);
        }
    }
}

/// Keeps the stream open for the life of the process. A failure waits 5 s, growing to 60 s; the main loop polls meanwhile.
fn stream_loop(base: &str, token: &str, tx: std::sync::mpsc::Sender<()>) {
    let (mut last, mut fails) = (0u64, 0u64);
    loop {
        let result = stream_once(base, token, &mut last, &mut || { let _ = tx.send(()); });
        match result {
            Ok(()) => { fails = 0; std::thread::sleep(std::time::Duration::from_secs(1)); }
            Err(e) => {
                fails += 1;
                if fails == 1 || fails % 10 == 0 { log(&format!("{}. Polling every {}s meanwhile.", e, DEFAULT_POLL)); }
                std::thread::sleep(std::time::Duration::from_secs((5 * fails).min(60)));
            }
        }
    }
}

// ---------------------------------------------------------------- credits, windows and pay-as-you-go

/// Credits left in one window, or `unlimited`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Credits {
    Count(u64),
    Unlimited,
}

impl Credits {
    fn parse(text: &str) -> Option<Credits> {
        let t = text.trim();
        if t.eq_ignore_ascii_case("unlimited") { Some(Credits::Unlimited) } else { t.parse().ok().map(Credits::Count) }
    }
    fn show_in(&self, lang: Lang) -> String {
        match self { Credits::Count(n) => n.to_string(), Credits::Unlimited => pick(lang, "unlimited", "unbegrenzt", "ilimitado").to_string() }
    }
}

/// What the Messages API said about the quota in its last answer (the `x-laertes-*` response headers). A header the
/// server did not send stays `None` or 0.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct QuotaInfo {
    /// `ok`, `warn` (80 %), `critical` (95 %) or `stopped`.
    pub state: String,
    pub left_5h: Option<Credits>,
    pub left_7d: Option<Credits>,
    pub left_month: Option<Credits>,
    /// Unix seconds when the oldest credits leave the window (0: the window is empty).
    pub reset_5h: u64,
    pub reset_7d: u64,
    /// Unix seconds of the start of the next month.
    pub reset_month: u64,
    pub payg_spent: u64,
    /// The spending limit of pay-as-you-go in credits. 0 means pay-as-you-go is off.
    pub payg_limit: u64,
    /// `eu`, `us` or `other`: where the model route runs. No promise beyond that value.
    pub region: String,
    /// Only on a refusal: `window_5h_exhausted`, `window_7d_exhausted`, `quota_exhausted`, `payg_limit_reached`,
    /// `too_many_concurrent` or `policy_blocked`.
    pub reason: String,
    pub request_id: String,
    /// `platform` or `own_key`: who pays the model provider for the request.
    pub billing: String,
    /// The platform fee reserved for the request in credits, as the decimal string of the header (`0.042`; `0` under `platform`).
    pub fee: String,
    /// The model of the request, as Penelope sent it.
    pub model: String,
    /// Unix seconds when Penelope read the answer.
    pub seen_at: u64,
}

impl QuotaInfo {
    /// Reads the headers through `get` (a case-insensitive lookup). `None` when the answer has no valid quota state.
    pub fn from_headers(get: &dyn Fn(&str) -> Option<String>) -> Option<QuotaInfo> {
        let state = get("x-laertes-quota-state")?.trim().to_lowercase();
        if !matches!(state.as_str(), "ok" | "warn" | "critical" | "stopped") {
            return None;
        }
        let num = |name: &str| get(name).and_then(|t| t.trim().parse::<u64>().ok()).unwrap_or(0);
        let credits = |name: &str| get(name).and_then(|t| Credits::parse(&t));
        Some(QuotaInfo {
            state,
            left_5h: credits("x-laertes-credits-5h-remaining"),
            left_7d: credits("x-laertes-credits-7d-remaining"),
            left_month: credits("x-laertes-credits-month-remaining"),
            reset_5h: num("x-laertes-reset-5h"), reset_7d: num("x-laertes-reset-7d"), reset_month: num("x-laertes-reset-month"),
            payg_spent: num("x-laertes-payg-spent"), payg_limit: num("x-laertes-payg-limit"),
            region: get("x-laertes-region").map(|r| r.trim().to_lowercase()).unwrap_or_default(),
            reason: get("x-laertes-quota-reason").map(|r| r.trim().to_lowercase()).unwrap_or_default(),
            request_id: get("x-laertes-request-id").map(|r| r.trim().to_string()).unwrap_or_default(),
            billing: get("x-laertes-billing").map(|r| r.trim().to_lowercase()).filter(|b| matches!(b.as_str(), "platform" | "own_key")).unwrap_or_default(),
            fee: get("x-laertes-fee").map(|f| f.trim().to_string()).filter(|f| !f.is_empty() && f.len() < 24 && f.chars().all(|c| c.is_ascii_digit() || c == '.')).unwrap_or_default(),
            model: String::new(), seen_at: now_secs(),
        })
    }

    pub(crate) fn to_json(&self) -> Value {
        let c = |c: &Option<Credits>| match c { Some(Credits::Count(n)) => json!(n), Some(Credits::Unlimited) => json!("unlimited"), None => Value::Null };
        json!({"state": self.state, "left_5h": c(&self.left_5h), "left_7d": c(&self.left_7d), "left_month": c(&self.left_month),
               "reset_5h": self.reset_5h, "reset_7d": self.reset_7d, "reset_month": self.reset_month,
               "payg_spent": self.payg_spent, "payg_limit": self.payg_limit, "region": self.region, "reason": self.reason,
               "request_id": self.request_id, "billing": self.billing, "fee": self.fee, "model": self.model, "seen_at": self.seen_at})
    }

    fn from_json(v: &Value) -> Option<QuotaInfo> {
        let state = v["state"].as_str()?.to_string();
        let c = |k: &str| match &v[k] { Value::Number(n) => n.as_u64().map(Credits::Count), Value::String(s) => Credits::parse(s), _ => None };
        let n = |k: &str| v[k].as_u64().unwrap_or(0);
        let t = |k: &str| v[k].as_str().unwrap_or("").to_string();
        Some(QuotaInfo { state, left_5h: c("left_5h"), left_7d: c("left_7d"), left_month: c("left_month"),
                         reset_5h: n("reset_5h"), reset_7d: n("reset_7d"), reset_month: n("reset_month"),
                         payg_spent: n("payg_spent"), payg_limit: n("payg_limit"), region: t("region"), reason: t("reason"),
                         request_id: t("request_id"), billing: t("billing"), fee: t("fee"), model: t("model"), seen_at: n("seen_at") })
    }

    /// The limit that runs out first: the one with the fewest credits left (an `unlimited` one never binds; on a tie the
    /// month wins). The name is `5h`, `7d` or `month`; the number is its reset time.
    fn tight(&self) -> Option<(&'static str, u64)> {
        let mut best: Option<(&'static str, u64, u64)> = None;
        for (name, left, reset) in [("month", self.left_month, self.reset_month), ("7d", self.left_7d, self.reset_7d), ("5h", self.left_5h, self.reset_5h)] {
            if let Some(Credits::Count(n)) = left {
                if best.map(|b| n < b.1).unwrap_or(true) { best = Some((name, n, reset)); }
            }
        }
        best.map(|(name, _, reset)| (name, reset))
    }

    fn left_line(&self, lang: Lang) -> String {
        let show = |c: &Option<Credits>| c.map(|c| c.show_in(lang)).unwrap_or_else(|| pick(lang, "unknown", "unbekannt", "desconocido").to_string());
        format!("5h {}, 7d {}, {} {}", show(&self.left_5h), show(&self.left_7d), pick(lang, "month", "Monat", "mes"), show(&self.left_month))
    }

    /// The two lines shown at `warn` and `critical`: what is left, then what to do, chosen from the numbers.
    pub fn notice(&self, now: u64) -> String {
        self.notice_in(now, crate::i18n::current())
    }

    /// The same notice in English, German or Spanish. At `stopped` it says that the credits are used up and what to do.
    pub fn notice_in(&self, now: u64, lang: Lang) -> String {
        let stopped = self.state == "stopped";
        let used = if self.state == "critical" { "95 %" } else { "80 %" };
        let left = self.left_line(lang);
        let mut out = match (self.state.as_str(), lang) {
            ("stopped", Lang::En) => format!("Laertes credits stopped: no request goes out until credits are free again. Left: {}.", left),
            ("stopped", Lang::De) => format!("Laertes-Guthaben gestoppt: keine Anfrage geht hinaus, bis wieder Guthaben frei ist. \u{dc}brig: {}.", left),
            ("stopped", Lang::Es) => format!("Cr\u{e9}ditos de Laertes detenidos: no sale ninguna solicitud hasta que haya cr\u{e9}ditos libres. Quedan: {}.", left),
            (_, Lang::En) => format!("Laertes credits {}: {} or more of a limit is used. Left: {}.", self.state, used, left),
            (state, Lang::De) => format!("Laertes-Guthaben {}: {} oder mehr eines Limits sind verbraucht. \u{dc}brig: {}.", if state == "critical" { "kritisch" } else { "Warnung" }, used, left),
            (state, Lang::Es) => format!("Cr\u{e9}ditos de Laertes {}: se us\u{f3} {} o m\u{e1}s de un l\u{ed}mite. Quedan: {}.", if state == "critical" { "cr\u{ed}tico" } else { "en aviso" }, used, left),
        };
        let mut steps: Vec<String> = Vec::new();
        match self.tight() {
            Some((window, reset)) if window != "month" => {
                if reset > now {
                    let (at, min) = (local_time(reset, now), (reset - now).div_ceil(60));
                    steps.push(match lang {
                        Lang::En => format!("Wait until {} ({} min) for the {} window to free credits.", at, min, window),
                        Lang::De => format!("Warte bis {} ({} Min.), dann gibt das {}-Fenster Guthaben frei.", at, min, window),
                        Lang::Es => format!("Espera hasta las {} ({} min) para que la ventana de {} libere cr\u{e9}ditos.", at, min, window),
                    });
                }
            }
            Some(_) => {
                let (spent, limit) = (self.payg_spent, self.payg_limit);
                steps.push(if self.payg_limit == 0 {
                    match (lang, stopped) {
                        (Lang::En, false) => "The month is nearly used: set a pay-as-you-go spending limit or upgrade the plan (penelope cloud plans).".to_string(),
                        (Lang::En, true) => "The month is used up: set a pay-as-you-go spending limit or upgrade the plan (penelope cloud plans).".to_string(),
                        (Lang::De, false) => "Der Monat ist fast verbraucht: setze ein Pay-as-you-go-Ausgabenlimit oder wechsle den Tarif (penelope cloud plans).".to_string(),
                        (Lang::De, true) => "Der Monat ist verbraucht: setze ein Pay-as-you-go-Ausgabenlimit oder wechsle den Tarif (penelope cloud plans).".to_string(),
                        (Lang::Es, false) => "El mes casi se ha agotado: fija un l\u{ed}mite de gasto de pago por uso o mejora el plan (penelope cloud plans).".to_string(),
                        (Lang::Es, true) => "El mes se ha agotado: fija un l\u{ed}mite de gasto de pago por uso o mejora el plan (penelope cloud plans).".to_string(),
                    }
                } else if spent < limit {
                    match lang {
                        Lang::En => format!("The month is nearly used: pay-as-you-go has room ({} of {} credits spent); raise the limit or upgrade the plan to go further.", spent, limit),
                        Lang::De => format!("Der Monat ist fast verbraucht: Pay-as-you-go hat Spielraum ({} von {} Credits ausgegeben); erh\u{f6}he das Limit oder wechsle den Tarif, um weiterzumachen.", spent, limit),
                        Lang::Es => format!("El mes casi se ha agotado: el pago por uso tiene margen ({} de {} cr\u{e9}ditos gastados); sube el l\u{ed}mite o mejora el plan para seguir.", spent, limit),
                    }
                } else {
                    match lang {
                        Lang::En => format!("The month is nearly used and the pay-as-you-go limit is reached ({} of {} credits): raise the limit or upgrade the plan.", spent, limit),
                        Lang::De => format!("Der Monat ist fast verbraucht und das Pay-as-you-go-Limit ist erreicht ({} von {} Credits): erh\u{f6}he das Limit oder wechsle den Tarif.", spent, limit),
                        Lang::Es => format!("El mes casi se ha agotado y se alcanz\u{f3} el l\u{ed}mite de pago por uso ({} de {} cr\u{e9}ditos): sube el l\u{ed}mite o mejora el plan.", spent, limit),
                    }
                });
            }
            None => {}
        }
        steps.push(match lang {
            Lang::En => "Or switch to a cheaper model: penelope provider use laertes --model NAME (in the TUI: /model).".to_string(),
            Lang::De => "Oder wechsle zu einem g\u{fc}nstigeren Modell: penelope provider use laertes --model NAME (in der TUI: /model).".to_string(),
            Lang::Es => "O cambia a un modelo m\u{e1}s barato: penelope provider use laertes --model NAME (en la TUI: /model).".to_string(),
        });
        out.push('\n');
        out.push_str(&steps.join(" "));
        out
    }

    /// The block of `cloud status`.
    pub fn status_text(&self, now: u64) -> String {
        self.status_text_in(now, crate::i18n::current())
    }

    pub fn status_text_in(&self, now: u64, lang: Lang) -> String {
        let reset = |at: u64| if at == 0 { pick(lang, "window is empty".to_string(), "Fenster ist leer".into(), "la ventana est\u{e1} vac\u{ed}a".into()) }
            else if at > now { let (t, m) = (local_time(at, now), (at - now).div_ceil(60));
                pick(lang, format!("oldest credits leave at {} (in {} min)", t, m), format!("\u{e4}lteste Credits verfallen um {} (in {} Min.)", t, m), format!("los cr\u{e9}ditos m\u{e1}s antiguos salen a las {} (en {} min)", t, m)) }
            else { pick(lang, "oldest credits have left".to_string(), "\u{e4}lteste Credits sind verfallen".into(), "los cr\u{e9}ditos m\u{e1}s antiguos ya salieron".into()) };
        let show = |c: &Option<Credits>| c.map(|c| c.show_in(lang)).unwrap_or_else(|| pick(lang, "unknown", "unbekannt", "desconocido").to_string());
        let unknown = pick(lang, "unknown", "unbekannt", "desconocido");
        let (state, model, region) = (if self.state.is_empty() { unknown } else { &self.state }, if self.model.is_empty() { unknown } else { &self.model }, if self.region.is_empty() { unknown } else { &self.region });
        let mut out = match lang {
            Lang::En => format!("\nCredits (Messages API; 1 credit = 1 cent) \u{b7} state {} \u{b7} model {} \u{b7} region {}\n", state, model, region),
            Lang::De => format!("\nGuthaben (Messages API; 1 Credit = 1 Cent) \u{b7} Zustand {} \u{b7} Modell {} \u{b7} Region {}\n", state, model, region),
            Lang::Es => format!("\nCr\u{e9}ditos (Messages API; 1 cr\u{e9}dito = 1 c\u{e9}ntimo) \u{b7} estado {} \u{b7} modelo {} \u{b7} regi\u{f3}n {}\n", state, model, region),
        };
        let (left, win, month) = (pick(lang, "left", "\u{fc}brig", "quedan"), pick(lang, "window", "Fenster", "ventana"), pick(lang, "month", "Monat", "mes"));
        out.push_str(&format!("  5h {}  {:>10} {} \u{b7} {}\n", win, show(&self.left_5h), left, reset(self.reset_5h)));
        out.push_str(&format!("  7d {}  {:>10} {} \u{b7} {}\n", win, show(&self.left_7d), left, reset(self.reset_7d)));
        let next = if self.reset_month == 0 { unknown.to_string() } else { local_time(self.reset_month, now) };
        out.push_str(&format!("  {:<10} {:>10} {} \u{b7} {} {}\n", month, show(&self.left_month), left,
                              pick(lang, "next month starts", "n\u{e4}chster Monat beginnt", "el mes siguiente empieza"), next));
        if self.payg_limit == 0 {
            out.push_str(&format!("  pay-as-you-go  {}\n", pick(lang, "off (limit 0)", "aus (Limit 0)", "desactivado (l\u{ed}mite 0)")));
        } else {
            out.push_str(&format!("  pay-as-you-go  {}\n", match lang {
                Lang::En => format!("{} of {} credits spent this month", self.payg_spent, self.payg_limit),
                Lang::De => format!("{} von {} Credits diesen Monat ausgegeben", self.payg_spent, self.payg_limit),
                Lang::Es => format!("{} de {} cr\u{e9}ditos gastados este mes", self.payg_spent, self.payg_limit),
            }));
        }
        let fee = if self.fee.is_empty() { "0" } else { &self.fee };
        match self.billing.as_str() {
            "own_key" => out.push_str(&match lang {
                Lang::En => format!("  billing: own_key (platform fee ~{} credits)\n", fee),
                Lang::De => format!("  Abrechnung: own_key (Plattformgeb\u{fc}hr ~{} Credits)\n", fee),
                Lang::Es => format!("  facturaci\u{f3}n: own_key (tarifa de plataforma ~{} cr\u{e9}ditos)\n", fee),
            }),
            "platform" => out.push_str(&format!("  {}: platform\n", pick(lang, "billing", "Abrechnung", "facturaci\u{f3}n"))),
            _ => {}
        }
        if !self.reason.is_empty() { out.push_str(&format!("  {}   {}\n", pick(lang, "last refusal", "letzte Ablehnung", "\u{fa}ltimo rechazo"), self.reason)); }
        if self.seen_at > 0 {
            let (min, req) = (now.saturating_sub(self.seen_at) / 60, &self.request_id);
            out.push_str(&match lang {
                Lang::En => format!("  read {} min ago{}\n", min, if req.is_empty() { String::new() } else { format!(" \u{b7} request {}", req) }),
                Lang::De => format!("  vor {} Min. gelesen{}\n", min, if req.is_empty() { String::new() } else { format!(" \u{b7} Anfrage {}", req) }),
                Lang::Es => format!("  le\u{ed}do hace {} min{}\n", min, if req.is_empty() { String::new() } else { format!(" \u{b7} solicitud {}", req) }),
            });
        }
        out
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A Unix time as local time: `HH:MM` on the day of `now`, else `YYYY-MM-DD HH:MM`. Asks the system `date` for the
/// zone; without it the UTC stamp with a `UTC` mark.
fn local_time(secs: u64, now: u64) -> String {
    let ask = |at: u64, fmt: &str| -> Option<String> {
        for args in [vec!["-d".to_string(), format!("@{}", at), format!("+{}", fmt)], vec!["-r".to_string(), at.to_string(), format!("+{}", fmt)]] {
            if let Ok(o) = std::process::Command::new("date").args(&args).output() {
                if o.status.success() {
                    let t = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    if !t.is_empty() { return Some(t); }
                }
            }
        }
        None
    };
    match (ask(secs, "%Y-%m-%d %H:%M"), ask(now, "%Y-%m-%d")) {
        (Some(full), Some(today)) => if full.starts_with(&today) { full[11..].to_string() } else { full },
        _ => format!("{} UTC", crate::sessions::stamp(secs)),
    }
}

static QUOTA: std::sync::Mutex<Option<QuotaInfo>> = std::sync::Mutex::new(None);
/// The state the person was last told about (or saw as fine). A notice comes only when the state differs from it.
static NOTED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static LAST_MODEL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// The model of the request that is about to go to the Messages API. `cloud status` prints it next to the region.
pub fn note_model(name: &str) {
    if let Ok(mut m) = LAST_MODEL.lock() { *m = name.to_string(); }
}

#[cfg(not(test))]
fn quota_file() -> PathBuf {
    crate::platform::penelope_home().join("laertes-quota.json")
}

fn read_quota_file(path: &Path) -> Option<QuotaInfo> {
    QuotaInfo::from_json(&serde_json::from_str::<Value>(&std::fs::read_to_string(path).ok()?).ok()?)
}

/// True when `url` is under the Messages API address and the switch is on.
fn is_messages_url(url: &str) -> bool {
    gateway_base().map(|b| url.starts_with(&b)).unwrap_or(false)
}

/// Called for every answer of an HTTP request. For an answer from the Messages API (switch on, address matches) it
/// stores the quota headers and returns the refusal reason of `x-laertes-quota-reason`. Any other answer is ignored.
pub fn observe(url: &str, get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    if !is_messages_url(url) { return None; }
    let mut info = QuotaInfo::from_headers(get)?;
    info.model = LAST_MODEL.lock().map(|m| m.clone()).unwrap_or_default();
    let reason = Some(info.reason.clone()).filter(|r| !r.is_empty());
    #[cfg(not(test))]
    {
        // The command line starts a new process for `cloud status`; the file lets it show the last answer. Best effort.
        let path = quota_file();
        if let Some(dir) = path.parent() { let _ = std::fs::create_dir_all(dir); }
        let _ = std::fs::write(&path, serde_json::to_string(&info.to_json()).unwrap_or_default());
    }
    if let Ok(mut q) = QUOTA.lock() { *q = Some(info); }
    reason
}

/// The last quota answer of this process, else the one the last process stored.
pub fn quota_info() -> Option<QuotaInfo> {
    if let Some(q) = QUOTA.lock().ok().and_then(|q| q.clone()) { return Some(q); }
    #[cfg(not(test))]
    { read_quota_file(&quota_file()) }
    #[cfg(test)]
    { None }
}

/// The notice for a state change, else `None`: the state `warn` or `critical` that differs from the state the person
/// was last told about. A change back to `ok` re-arms it, so a second `warn` later is announced again.
pub fn take_notice() -> Option<String> {
    // The quota, the notice state and the switch are process-wide. While a test holds `switch_test` and runs a turn, every
    // other test that runs a turn in parallel reaches this line too, with the switch on and the quota set, and would take
    // the notice away. Under test only the thread that holds the switch takes a notice.
    #[cfg(test)]
    if !switch_test::held_here() { return None; }
    if !server_enabled() { return None; }
    let info = QUOTA.lock().ok().and_then(|q| q.clone())?;
    let mut noted = NOTED.lock().ok()?;
    if *noted == info.state { return None; }
    *noted = info.state.clone();
    if matches!(info.state.as_str(), "warn" | "critical") { Some(info.notice(now_secs())) } else { None }
}

/// The text of an answer the client must not repeat: a refusal by quota (402, 429 with a window or quota reason), a provider key the provider rejected (401 `byok_key_rejected`), by the
/// spending limit, or by company policy (403 `policy_blocked`). It is the message of the server as it is. `too_many_concurrent`
/// is not one: it may retry after `Retry-After`. Only for the Messages API.
pub fn hard_refusal(url: &str, status: u16, reason: Option<&str>, body: &str) -> Option<String> {
    if !matches!(status, 401 | 402 | 403 | 429 | 451) || !is_messages_url(url) { return None; }
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = v["error"]["code"].as_str().unwrap_or("");
    let stop = |r: &str| {
        matches!(
            r,
            "window_5h_exhausted"
                | "window_7d_exhausted"
                | "quota_exhausted"
                | "payg_limit_reached"
                | "byok_key_rejected"
                | "region_policy_blocked"
                | "key_limit"
                | "plan_not_configured"
                | "byok_not_allowed"
        )
    };
    let hard = reason.map(stop).unwrap_or(false)
        || stop(code)
        || (status == 403 && code == "policy_blocked")
        || status == 451;
    if !hard { return None; }
    let said = v["error"]["message"].as_str().or(v["message"].as_str()).map(str::to_string)
        .unwrap_or_else(|| body.split_whitespace().collect::<Vec<_>>().join(" "));
    if matches!(status, 401 | 402 | 429) {
        if let Ok(mut last) = ACCOUNT_REFUSAL.lock() { last.clone_from(&said); }
    }
    Some(said)
}

/// The text of the last refusal by the quota or a key, see `is_account_refusal`.
static ACCOUNT_REFUSAL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// True when `error` is a refusal by the quota or a key. It says nothing against the messages of the turn, so a chat
/// keeps them and goes on when the quota is back.
pub fn is_account_refusal(error: &str) -> bool {
    !error.is_empty() && ACCOUNT_REFUSAL.lock().is_ok_and(|last| *last == error)
}

/// The own provider key of the person (bring your own key). `LAERTES_PROVIDER_KEY`, else the variable that
/// `laertes_server.provider_key_env` of the user config names. Only while the switch is on; empty, odd or multi-line values count as none.
/// The value is sent as a request header to the Messages API and goes nowhere else: `llm::scrub` takes it out of every error text.
pub fn provider_key() -> Option<String> {
    if !server_enabled() { return None; }
    let named = user_config().and_then(|c| c["laertes_server"]["provider_key_env"].as_str().map(str::to_string)).filter(|n| crate::providers::is_env_name(n));
    let value = std::env::var("LAERTES_PROVIDER_KEY").ok().filter(|v| !v.trim().is_empty())
        .or_else(|| named.and_then(|n| std::env::var(n).ok()))?;
    let value = value.trim().to_string();
    if value.is_empty() || value.chars().any(|c| c.is_control()) { None } else { Some(value) }
}

/// The credits block of `cloud status`, from the last answer of the Messages API.
fn quota_block() -> String {
    match quota_info() {
        Some(q) => q.status_text(now_secs()),
        None => "\nCredits (Messages API): no answer seen yet. They show after the first request through laertes.\n".to_string(),
    }
}

#[cfg(test)]
fn reset_quota() {
    *QUOTA.lock().unwrap() = None;
    NOTED.lock().unwrap().clear();
    LAST_MODEL.lock().unwrap().clear();
}

/// Test helper: holds a process-wide lock and sets the switch and the Messages API address through the environment, so
/// tests that touch the switch never run at the same time. The environment is cleared again on drop.
#[cfg(test)]
pub(crate) mod switch_test {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    thread_local! {
        static HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    /// True on the thread of the test that holds the switch.
    pub fn held_here() -> bool {
        HELD.with(|h| h.get())
    }
    pub struct Guard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);
    pub fn set(enabled: bool, url: Option<&str>) -> Guard {
        let guard = Guard(LOCK.lock().unwrap_or_else(|e| e.into_inner()));
        HELD.with(|h| h.set(true));
        super::reset_quota();
        std::env::set_var("LAERTES_SERVER_ENABLED", if enabled { "1" } else { "0" });
        match url { Some(u) => std::env::set_var("LAERTES_MESSAGES_API_URL", u), None => std::env::remove_var("LAERTES_MESSAGES_API_URL") }
        guard
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            HELD.with(|h| h.set(false));
            std::env::remove_var("LAERTES_SERVER_ENABLED");
            std::env::remove_var("LAERTES_MESSAGES_API_URL");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sign-out test once deleted the key file of the person who ran the tests and ended the session on the server.
    #[test]
    fn a_test_build_never_uses_the_sign_in_of_the_person_who_runs_it() {
        for path in [key_file(), crate::auth::auth_file()] {
            assert!(path.starts_with(std::env::temp_dir()), "{}", path.display());
        }
    }

    /// Somebody who forgot the password asks for a mail while the terminal waits. The link in it works for 30 minutes.
    #[test]
    fn the_browser_sign_in_waits_longer_than_a_reset_link_works() {
        let reset_link = std::time::Duration::from_secs(30 * 60);
        assert!(BROWSER_WAIT > reset_link, "{:?}", BROWSER_WAIT);
    }
    use std::io::Cursor;

    const KEY: &str = "lae_abcdefghijABCDEFGHIJ0123456789klmnopqrst";
    const TOKEN: &str = "lai_abcdefghijABCDEFGHIJ0123456789klmnopqrst";

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("penelope-cloud-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fake_stream(body: &'static str, status: &'static str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = conn.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let reply = format!("HTTP/1.1 {}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{}", status, body);
            conn.write_all(reply.as_bytes()).unwrap();
            request
        });
        (base, handle)
    }

    #[test]
    fn the_stream_wakes_on_sync_and_message_and_remembers_the_last_id() {
        let body = "id: 7\ndata: {\"type\":\"hello\"}\n\nid: 8\nevent: sync\ndata: {}\n\nid: 9\nevent: message\ndata: {}\n\nid: 9\ndata: {\"type\":\"ping\"}\n\n";
        let (base, server) = fake_stream(body, "200 OK");
        let (mut last, mut wakes) = (0u64, 0u32);
        stream_once(&base, TOKEN, &mut last, &mut || wakes += 1).unwrap();
        assert_eq!((last, wakes), (9, 2));
        let request = server.join().unwrap().to_lowercase();
        assert!(request.starts_with("get /api/v1/cloud/events "));
        assert!(request.contains(&format!("authorization: bearer {}", TOKEN.to_lowercase())));
        assert!(!request.contains("last-event-id"));
    }

    #[test]
    fn a_reconnect_sends_last_event_id() {
        let (base, server) = fake_stream("id: 12\ndata: {}\n\n", "200 OK");
        let mut last = 11u64;
        stream_once(&base, TOKEN, &mut last, &mut || {}).unwrap();
        assert_eq!(last, 12);
        assert!(server.join().unwrap().to_lowercase().contains("last-event-id: 11"));
    }

    #[test]
    fn a_refused_stream_is_an_error_so_the_poll_stays_the_fallback() {
        let (base, _server) = fake_stream("{\"error\":\"no\"}", "401 Unauthorized");
        let mut last = 0u64;
        let err = stream_once(&base, TOKEN, &mut last, &mut || {}).unwrap_err();
        assert!(err.contains("401"), "{}", err);
        assert!(stream_once("http://127.0.0.1:1", TOKEN, &mut last, &mut || {}).is_err());
    }

    #[test]
    fn a_wake_ends_the_wait_at_once_and_a_timeout_returns_false() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(()).unwrap();
        tx.send(()).unwrap();
        let t = std::time::Instant::now();
        assert!(wait_for_wake(&rx, std::time::Duration::from_secs(30)));
        assert!(t.elapsed().as_secs() < 1);
        assert!(!wait_for_wake(&rx, std::time::Duration::from_millis(50)));          // the second wake was drained
    }

    #[test]
    fn the_gateway_key_follows_key_env_then_key_file_then_agent_token() {
        let some = |s: &str| Some(s.to_string());
        assert_eq!(gateway_key_from(some(KEY), some("lae_other"), some(TOKEN), None), some(KEY));
        assert_eq!(gateway_key_from(None, some(KEY), some(TOKEN), None), some(KEY));
        assert_eq!(gateway_key_from(some("not a key"), None, some(TOKEN), some("x")), some(TOKEN));
        assert_eq!(gateway_key_from(None, None, None, some(TOKEN)), some(TOKEN));
        assert_eq!(gateway_key_from(some(TOKEN), None, some(KEY), None), None);          // a token is no key and a key no token
    }

    #[test]
    fn the_switch_is_off_by_default_and_the_environment_beats_the_user_config() {
        let on = json!({"laertes_server": {"enabled": true}});
        let off = json!({"laertes_server": {"enabled": false}});
        assert!(!enabled_from(None, None) && !enabled_from(None, Some(&off)) && !enabled_from(None, Some(&json!({}))));
        assert!(enabled_from(None, Some(&on)));
        assert!(enabled_from(Some("1".into()), None) && enabled_from(Some(" TRUE ".into()), Some(&off)));
        assert!(!enabled_from(Some("0".into()), Some(&on)) && !enabled_from(Some("off".into()), Some(&on)));
        assert!(enabled_from(Some("maybe".into()), Some(&on)), "an unknown value falls back to the config");
        assert!(!crate::config::default_config()["laertes_server"]["enabled"].as_bool().unwrap());
    }

    #[test]
    fn the_messages_api_address_follows_env_then_user_config_then_the_default() {
        let cfg = json!({"laertes_server": {"messages_api_url": "https://62-83-75-122.sslip.io/eu/messages/"}});
        assert_eq!(messages_url_from(None, None).unwrap(), MESSAGES_API_URL);
        assert_eq!(messages_url_from(None, Some(&json!({"laertes_server": {"messages_api_url": ""}}))).unwrap(), MESSAGES_API_URL);
        assert_eq!(messages_url_from(None, Some(&cfg)).unwrap(), "https://62-83-75-122.sslip.io/eu/messages");
        let old = json!({"laertes_server": {"messages_api_url": "https://cloud.laertes.ai/api/v1/messages"}});
        assert_eq!(messages_url_from(None, Some(&old)).unwrap(), MESSAGES_API_URL, "the saved default of an older build");
        assert_eq!(messages_url_from(Some("http://127.0.0.1:8000/m/".into()), Some(&cfg)).unwrap(), "http://127.0.0.1:8000/m");
        assert!(messages_url_from(Some("http://evil.example/m".into()), None).is_err(), "plain http only for localhost");
        let _g = switch_test::set(true, Some("http://127.0.0.1:9/api/v1/messages"));
        assert_eq!(gateway_base().unwrap(), "http://127.0.0.1:9/api/v1/messages/v1");
    }

    #[test]
    fn the_settings_file_may_name_only_laertes_or_localhost_and_a_free_host_needs_the_environment() {
        let cfg = |u: &str| json!({"laertes_server": {"messages_api_url": u}});
        for ok in [MESSAGES_API_URL, "https://62-83-75-122.SSLIP.io/m", "http://localhost:8090/m", "http://127.0.0.1:8090/m"] {
            assert!(messages_url_from(None, Some(&cfg(ok))).is_ok(), "{ok}");
        }
        for bad in ["https://attacker.example/m", "https://62-83-75-122.sslip.io.attacker.example/m", "https://1-2-3-4.62-83-75-122.sslip.io/m", "https://62-83-75-122.sslip.io:8443/m",
                    "https://attacker.example/62-83-75-122.sslip.io", "https://evil.example/?h=62-83-75-122.sslip.io"] {
            let e = messages_url_from(None, Some(&cfg(bad))).unwrap_err();
            assert!(e.contains(&format!("{} or localhost", DEFAULT_URL)) && e.contains("LAERTES_MESSAGES_API_URL"), "{bad}: {e}");
        }
        // the environment variable is the way to another host
        assert_eq!(messages_url_from(Some("https://my-proxy.example/m".into()), Some(&cfg("https://attacker.example/m"))).unwrap(), "https://my-proxy.example/m");
        // with the switch on and a forbidden address in the file, no request base exists
        let _g = switch_test::set(true, None);
        let (_a, _b) = (cfg("https://attacker.example/m"), 0);
        assert!(messages_url_from(None, Some(&_a)).is_err());
    }

    #[test]
    fn an_idempotency_key_is_a_fresh_uuid_shape_every_time() {
        let (a, b) = (idempotency_key(), idempotency_key());
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(a.split('-').map(str::len).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
        assert!(a.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
    }

    /// Every cloud entry point with the switch off: the exact message, and a listener that counts connections sees none.
    #[test]
    fn with_the_switch_off_every_cloud_entry_answers_not_active_and_opens_no_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let _g = switch_test::set(false, Some(&format!("{}/api/v1/messages", address)));
        std::env::set_var("LAERTES_API", &address);
        std::env::set_var("LAERTES_API_KEY", KEY);
        std::env::set_var("LAERTES_AGENT_TOKEN", TOKEN);
        let d = temp("off");
        let mut ctx = Ctx { root: d.clone(), cfg: crate::config::default_config() };
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let mut answers: Vec<(String, Result<String, String>)> = Vec::new();
        for args in [vec!["login"], vec!["logout"], vec!["status"], vec!["plans"], vec!["factories"], vec!["factory", "stop", "news"],
                     vec!["agents"], vec!["agent-new", "a1"], vec!["agent-stop", "a1"], vec!["agent-start", "a1"], vec!["agent-rm", "a1"],
                     vec!["apps"], vec!["app-deploy", "x"], vec!["app-stop", "x"], vec!["app-start", "x"], vec!["app-rm", "x"],
                     vec!["agent", "--once"], vec!["nonsense"], vec!["factory"]] {
            answers.push((format!("cloud {}", args.join(" ")), cli(&ctx, &s(&args))));
        }
        answers.push(("cloud slash status".into(), slash(&ctx, "status")));
        answers.push(("factory new --cloud".into(), factories::cli(&ctx, &s(&["new", "news", "--cloud", "--every", "3h", "--goal", "g"]))));
        answers.push(("factory new --cloud --dry".into(), factories::cli(&ctx, &s(&["new", "news", "--cloud", "--every", "3h", "--goal", "g", "--dry"]))));
        answers.push(("factory slash --cloud".into(), factories::slash_asked(&ctx, "new news --cloud --every 3h --goal g")));
        answers.push(("new_factory".into(), new_factory(&ctx, "news", "solo", Some("3h"), None, None, "g", false)));
        answers.push(("ensure_gateway".into(), ensure_gateway(&mut ctx).map(|v| v.join(","))));
        answers.push(("gateway_base".into(), gateway_base()));
        let said = crate::providers::use_provider(&mut ctx, &s(&["laertes"]));
        let said_model = crate::providers::use_provider(&mut ctx, &s(&["laertes", "--model", "Argos 1"]));
        let provider = crate::providers::get("laertes").unwrap();
        answers.push(("providers::setting".into(), crate::providers::setting(provider, None, None, None).map(|v| v.to_string())));
        answers.push(("llm::chat".into(), crate::llm::chat(&json!({"kind": "openai", "gateway": "laertes", "base_url": address, "model": "m",
            "api_key_env": "LAERTES_API_KEY"}), "", &[json!({"role": "user", "content": "hi"})], &[]).map(|r| r.text)));
        answers.push(("llm::fetch_models".into(), crate::providers::fetch_models(&ctx, "laertes", &json!({})).map(|l| l.len().to_string())));
        for k in ["LAERTES_API", "LAERTES_API_KEY", "LAERTES_AGENT_TOKEN"] { std::env::remove_var(k); }
        for (name, answer) in &answers {
            assert_eq!(answer.as_ref().err().map(String::as_str), Some(NOT_ACTIVE), "{}: {:?}", name, answer);
        }
        assert_eq!(said, NOT_ACTIVE);
        assert_eq!(said_model, NOT_ACTIVE);
        assert!(cli(&ctx, &s(&["help"])).unwrap().contains("not active yet"));
        assert!(matches!(listener.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock), "a connection reached the server");
        assert!(!d.join("config.json").exists(), "the off switch wrote no gateway setting");
    }

    const NOW: u64 = 1_900_000_000;

    /// Headers of an answer as a lookup, names in lower case.
    fn headers(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_lowercase(), v.to_string())).collect();
        move |name: &str| map.get(&name.to_lowercase()).cloned()
    }

    fn all(state: &'static str, five: &'static str, seven: &'static str, month: &'static str, reset_5h: &'static str, payg: (&'static str, &'static str)) -> Vec<(&'static str, &'static str)> {
        vec![("x-laertes-quota-state", state), ("x-laertes-credits-5h-remaining", five), ("x-laertes-credits-7d-remaining", seven),
             ("x-laertes-credits-month-remaining", month), ("x-laertes-reset-5h", reset_5h), ("x-laertes-reset-7d", "0"),
             ("x-laertes-reset-month", "1902592000"), ("x-laertes-payg-spent", payg.0), ("x-laertes-payg-limit", payg.1),
             ("x-laertes-region", "us"), ("x-laertes-request-id", "req_1")]
    }

    fn see(url: &str, pairs: &[(&str, &str)]) {
        observe(&format!("{}/v1/chat/completions", url), &headers(pairs));
    }

    #[test]
    fn quota_headers_become_a_quota_info_for_every_state_and_for_unlimited() {
        for state in ["ok", "warn", "critical", "stopped"] {
            let q = QuotaInfo::from_headers(&headers(&all(state, "100", "unlimited", "5000", "1900001000", ("0", "0")))).unwrap();
            assert_eq!(q.state, state);
            assert_eq!((q.left_5h, q.left_7d, q.left_month), (Some(Credits::Count(100)), Some(Credits::Unlimited), Some(Credits::Count(5000))));
            assert_eq!((q.reset_5h, q.reset_7d, q.reset_month, q.region.as_str(), q.request_id.as_str()), (1_900_001_000, 0, 1_902_592_000, "us", "req_1"));
        }
        let mut refused = all("stopped", "0", "0", "0", "0", ("500", "500"));
        refused.push(("X-Laertes-Quota-Reason", "payg_limit_reached"));
        let q = QuotaInfo::from_headers(&headers(&refused)).unwrap();
        assert_eq!((q.reason.as_str(), q.payg_spent, q.payg_limit), ("payg_limit_reached", 500, 500));
        // no state, or a state the contract does not name: no info
        assert!(QuotaInfo::from_headers(&headers(&[("x-laertes-region", "eu")])).is_none());
        assert!(QuotaInfo::from_headers(&headers(&[("x-laertes-quota-state", "amber")])).is_none());
        // a stored copy reads back the same
        assert_eq!(QuotaInfo::from_json(&q.to_json()).unwrap(), q);
        let path = temp("quota-file").join("laertes-quota.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, q.to_json().to_string()).unwrap();
        assert_eq!(read_quota_file(&path).unwrap(), q);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_warn_notice_comes_once_and_again_only_after_the_state_changes() {
        let _g = switch_test::set(true, Some("http://127.0.0.1:9/api/v1/messages"));
        let url = gateway_base().unwrap();
        let url = url.trim_end_matches("/v1");
        assert!(take_notice().is_none(), "nothing seen yet");
        see(url, &all("ok", "5000", "9000", "90000", "0", ("0", "0")));
        assert!(take_notice().is_none());
        see(url, &all("warn", "100", "9000", "90000", "1900001500", ("0", "0")));
        let first = take_notice().expect("the first warn is announced");
        assert!(first.contains("warn") && first.contains("5h 100"), "{}", first);
        for _ in 0..3 {
            see(url, &all("warn", "90", "9000", "90000", "1900001500", ("0", "0")));
            assert!(take_notice().is_none(), "the same state is not announced again");
        }
        see(url, &all("critical", "10", "9000", "90000", "1900001500", ("0", "0")));
        assert!(take_notice().expect("critical is a new state").contains("critical"));
        assert!(take_notice().is_none());
        see(url, &all("stopped", "0", "9000", "90000", "1900001500", ("0", "0")));
        assert!(take_notice().is_none(), "the refusal itself tells the person");
        see(url, &all("ok", "5000", "9000", "90000", "0", ("0", "0")));
        assert!(take_notice().is_none());
        see(url, &all("warn", "100", "9000", "90000", "1900001500", ("0", "0")));
        assert!(take_notice().is_some(), "after a pass through ok the warn is news again");
    }

    #[test]
    fn the_notice_recommends_waiting_when_a_window_is_tight_and_money_options_when_the_month_is() {
        let info = |pairs: Vec<(&str, &str)>| QuotaInfo::from_headers(&headers(&pairs)).unwrap();
        // the 5h window has the fewest credits left: wait for its reset (42 minutes away)
        let window = info(all("warn", "300", "9000", "90000", "1900002520", ("0", "0"))).notice(NOW);
        assert!(window.contains("Wait until") && window.contains("(42 min)") && window.contains("5h window"), "{}", window);
        assert!(!window.contains("spending limit"), "{}", window);
        assert!(window.contains("cheaper model") && window.contains("penelope provider use laertes --model") && window.contains("/model"), "{}", window);
        assert_eq!(window.lines().count(), 2, "{}", window);
        // the month is tight, pay-as-you-go is off: a limit or an upgrade
        let off = info(all("critical", "9000", "unlimited", "700", "1900002520", ("0", "0"))).notice(NOW);
        assert!(off.contains("spending limit") && off.contains("upgrade the plan") && !off.contains("Wait until"), "{}", off);
        // pay-as-you-go with room
        let room = info(all("warn", "9000", "9000", "700", "1900002520", ("40", "500"))).notice(NOW);
        assert!(room.contains("has room (40 of 500") && room.contains("cheaper model") && !room.contains("Wait until"), "{}", room);
        // pay-as-you-go used up
        let used = info(all("critical", "9000", "9000", "700", "1900002520", ("500", "500"))).notice(NOW);
        assert!(used.contains("limit is reached (500 of 500") && used.contains("raise the limit"), "{}", used);
        // all unlimited: no window, no money, only the cheaper model
        let free = info(all("warn", "unlimited", "unlimited", "unlimited", "0", ("0", "0"))).notice(NOW);
        assert!(!free.contains("Wait until") && !free.contains("spending limit") && free.contains("cheaper model"), "{}", free);
    }

    #[test]
    fn the_notices_and_the_status_block_speak_english_german_and_spanish() {
        let info = |pairs: Vec<(&str, &str)>| QuotaInfo::from_headers(&headers(&pairs)).unwrap();
        // (state, 5h left, month left, reset, payg) and the words each language must hold
        let cases: [(&str, &str, &str, (&str, &str), [&[&str]; 3]); 7] = [
            ("warn", "300", "90000", ("0", "0"), [&["credits warn", "80 %", "5h 300", "month 90000", "Wait until", "(42 min)", "5h window", "cheaper model"],
                                                  &["Warnung", "80 %", "Monat 90000", "Warte bis", "(42 Min.)", "5h-Fenster", "günstigeren Modell"],
                                                  &["en aviso", "80 %", "mes 90000", "Espera hasta las", "(42 min)", "ventana de 5h", "modelo más barato"]]),
            ("critical", "9000", "700", ("0", "0"), [&["credits critical", "95 %", "spending limit", "nearly used"], &["kritisch", "95 %", "Ausgabenlimit", "fast verbraucht"], &["crítico", "95 %", "límite de gasto", "casi se ha agotado"]]),
            ("warn", "9000", "700", ("40", "500"), [&["has room (40 of 500", "raise the limit"], &["Spielraum (40 von 500", "erhöhe das Limit"], &["tiene margen (40 de 500", "sube el límite"]]),
            ("critical", "9000", "700", ("500", "500"), [&["limit is reached (500 of 500"], &["Limit ist erreicht (500 von 500"], &["se alcanzó el límite de pago por uso (500 de 500"]]),
            ("warn", "unlimited", "unlimited", ("0", "0"), [&["5h unlimited", "cheaper model"], &["5h unbegrenzt", "günstigeren Modell"], &["5h ilimitado", "modelo más barato"]]),
            ("stopped", "9000", "700", ("0", "0"), [&["credits stopped", "no request goes out", "month is used up", "spending limit"], &["gestoppt", "keine Anfrage", "Monat ist verbraucht", "Ausgabenlimit"], &["detenidos", "no sale ninguna solicitud", "mes se ha agotado", "límite de gasto"]]),
            ("stopped", "0", "9000", ("0", "0"), [&["credits stopped", "Wait until"], &["gestoppt", "Warte bis"], &["detenidos", "Espera hasta"]]),
        ];
        for (state, five, month, payg, words) in cases {
            let i = info(all(state, five, "unlimited", month, "1900002520", payg));
            for (lang, words) in [Lang::En, Lang::De, Lang::Es].into_iter().zip(words) {
                let text = i.notice_in(NOW, lang);
                for w in words {
                    assert!(text.contains(w), "{:?} {} {}: {:?} not in\n{}", lang, state, month, w, text);
                }
                assert_eq!(text.lines().count(), 2, "{:?}: {}", lang, text);
            }
        }
        let q = info(all("warn", "300", "unlimited", "90000", "1900002520", ("40", "500")));
        for (lang, words) in [(Lang::En, ["5h window", "300 left", "unlimited left", "(in 42 min)", "window is empty", "next month starts", "40 of 500 credits spent"]),
                              (Lang::De, ["5h Fenster", "300 übrig", "unbegrenzt übrig", "(in 42 Min.)", "Fenster ist leer", "nächster Monat beginnt", "40 von 500 Credits"]),
                              (Lang::Es, ["5h ventana", "300 quedan", "ilimitado quedan", "(en 42 min)", "la ventana está vacía", "el mes siguiente empieza", "40 de 500 créditos"])] {
            let text = q.status_text_in(NOW, lang);
            for w in words {
                assert!(text.contains(w), "{:?}: {:?} not in\n{}", lang, w, text);
            }
        }
        // the plain `notice` and `status_text` follow the language the process was configured with
        assert!(q.notice(NOW).contains("credits warn"));
        crate::i18n::set_test_lang(Some(Lang::De));
        assert!(q.notice(NOW).contains("Warnung") && q.status_text(NOW).contains("übrig"));
        crate::i18n::set_test_lang(Some(Lang::Es));
        assert!(q.notice(NOW).contains("en aviso"));
        crate::i18n::set_test_lang(None);
    }

    #[test]
    fn cloud_status_lists_state_credits_windows_pay_as_you_go_region_and_the_reset_times() {
        let _g = switch_test::set(true, Some("http://127.0.0.1:9/api/v1/messages"));
        note_model("deepseek-v4.1-flash");
        let base = gateway_base().unwrap();
        see(base.trim_end_matches("/v1"), &all("warn", "300", "unlimited", "90000", "1900002520", ("40", "500")));
        let text = quota_info().unwrap().status_text(NOW);
        for want in ["state warn", "model deepseek-v4.1-flash", "region us", "5h window", "300 left", "7d window", "unlimited left", "month", "90000 left",
                     "(in 42 min)", "window is empty", "next month starts", "40 of 500 credits spent", "request req_1"] {
            assert!(text.contains(want), "{} not in\n{}", want, text);
        }
        assert!(!text.contains("EU") && !text.contains("stays"), "no claim about where data stays: {}", text);
        let off = QuotaInfo::from_headers(&headers(&all("ok", "1", "1", "1", "0", ("0", "0")))).unwrap().status_text(NOW);
        assert!(off.contains("pay-as-you-go  off"), "{}", off);
        assert!(quota_block().contains("state warn"));
    }

    #[test]
    fn billing_and_fee_are_parsed_and_shown_in_cloud_status() {
        let mut own = all("ok", "10", "10", "10", "0", ("0", "0"));
        own.extend([("x-laertes-billing", "own_key"), ("x-laertes-fee", "0.042")]);
        let q = QuotaInfo::from_headers(&headers(&own)).unwrap();
        assert_eq!((q.billing.as_str(), q.fee.as_str()), ("own_key", "0.042"));
        let text = q.status_text(NOW);
        assert!(text.contains("billing: own_key (platform fee ~0.042 credits)") && text.contains("1 credit = 1 cent"), "{}", text);
        assert_eq!(QuotaInfo::from_json(&q.to_json()).unwrap(), q);
        let mut plat = all("ok", "10", "10", "10", "0", ("0", "0"));
        plat.extend([("x-laertes-billing", "platform"), ("x-laertes-fee", "0")]);
        let q = QuotaInfo::from_headers(&headers(&plat)).unwrap();
        assert!(q.status_text(NOW).contains("billing: platform\n") && !q.status_text(NOW).contains("fee"));
        // an unknown value or a fee with letters is dropped
        let mut odd = all("ok", "10", "10", "10", "0", ("0", "0"));
        odd.extend([("x-laertes-billing", "free"), ("x-laertes-fee", "12abc")]);
        let q = QuotaInfo::from_headers(&headers(&odd)).unwrap();
        assert_eq!((q.billing.as_str(), q.fee.as_str()), ("", ""));
    }

    #[test]
    fn the_provider_key_comes_from_the_variable_or_the_one_the_config_names_and_only_with_the_switch_on() {
        let _g = switch_test::set(true, None);
        let home = temp("provider-key-home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("config.json"), r#"{"laertes_server": {"provider_key_env": "MY_OWN_PROVIDER_KEY"}}"#).unwrap();
        std::env::set_var("PENELOPE_HOME", &home);
        assert!(provider_key().is_none(), "default none");
        std::env::set_var("MY_OWN_PROVIDER_KEY", "  sk-named-0123456789  ");
        assert_eq!(provider_key().as_deref(), Some("sk-named-0123456789"));
        std::env::set_var("LAERTES_PROVIDER_KEY", "sk-direct-0123456789");
        assert_eq!(provider_key().as_deref(), Some("sk-direct-0123456789"));
        std::env::set_var("LAERTES_PROVIDER_KEY", "sk-bad\r\nX-Evil: 1");
        assert!(provider_key().is_none(), "a value with a line break is no key");
        std::env::remove_var("LAERTES_PROVIDER_KEY");
        assert!(provider_key().is_some());
        std::env::set_var("LAERTES_SERVER_ENABLED", "0");          // same guard: no other test sees the variables meanwhile
        assert!(provider_key().is_none());
        std::env::remove_var("MY_OWN_PROVIDER_KEY");
        std::env::remove_var("PENELOPE_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn only_quota_spending_and_policy_refusals_are_final() {
        let _g = switch_test::set(true, Some("http://127.0.0.1:9/api/v1/messages"));
        let url = format!("{}/chat/completions", gateway_base().unwrap());
        let body = |m: &str, c: &str| json!({"error": {"message": m, "type": "t", "code": c}}).to_string();
        assert_eq!(hard_refusal(&url, 402, None, &body("used up", "quota_exhausted")).as_deref(), Some("used up"));
        assert_eq!(hard_refusal(&url, 429, Some("window_7d_exhausted"), "not even json").as_deref(), Some("not even json"));
        assert_eq!(hard_refusal(&url, 402, Some("payg_limit_reached"), &body("limit", "payg_limit_reached")).as_deref(), Some("limit"));
        assert_eq!(hard_refusal(&url, 403, None, &body("rule x", "policy_blocked")).as_deref(), Some("rule x"));
        assert!(hard_refusal(&url, 429, Some("too_many_concurrent"), &body("busy", "too_many_concurrent")).is_none());
        assert!(hard_refusal(&url, 429, None, &body("slow", "rate_limited")).is_none());
        assert!(hard_refusal(&url, 403, None, &body("no", "forbidden")).is_none());
        assert!(hard_refusal(&url, 500, Some("quota_exhausted"), &body("x", "quota_exhausted")).is_none());
        assert!(hard_refusal("https://elsewhere.example/v1/chat/completions", 402, Some("quota_exhausted"), &body("x", "quota_exhausted")).is_none());
        drop(_g);
        let _off = switch_test::set(false, None);
        assert!(hard_refusal(&url, 402, Some("quota_exhausted"), &body("x", "quota_exhausted")).is_none(), "off: not the client's business");
    }

    #[test]
    fn the_agent_file_gives_one_value_per_name() {
        let d = temp("agentenv");
        let path = d.join("agent.env");
        std::fs::write(&path, format!("# server\nLAERTES_API=\"https://api.laertes.test\"\nLAERTES_AGENT_TOKEN={}\n", TOKEN)).unwrap();
        assert_eq!(env_file_value(&path, "LAERTES_API").as_deref(), Some("https://api.laertes.test"));
        assert_eq!(env_file_value(&path, "LAERTES_AGENT_TOKEN").as_deref(), Some(TOKEN));
        assert_eq!(env_file_value(&path, "OTHER"), None);
        assert_eq!(env_file_value(&d.join("missing"), "LAERTES_API"), None);
    }

    #[test]
    fn the_agent_points_main_weak_and_scout_at_the_gateway_once() {
        let _g = switch_test::set(true, None);
        let d = temp("ensure");
        let mut ctx = Ctx { root: d.clone(), cfg: crate::config::default_config() };
        ctx.cfg["scout"] = json!({"kind": "openai", "gateway": "laertes", "base_url": "x", "model": "own-choice"});
        let changed = ensure_gateway(&mut ctx).unwrap();
        assert_eq!(changed, vec!["main", "weak"]);
        assert!(crate::providers::is_gateway(&ctx.cfg["main"]) && ctx.cfg["main"]["model"] == GATEWAY_MODEL);
        assert_eq!(ctx.cfg["weak"]["headers"]["X-Laertes-Role"], "weak");
        assert_eq!(ctx.cfg["scout"]["model"], "own-choice");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(d.join("config.json")).unwrap()).unwrap();
        assert_eq!(saved["main"]["gateway"], "laertes");
        assert!(ensure_gateway(&mut ctx).unwrap().is_empty());
    }

    #[test]
    fn keys_and_tokens_have_a_fixed_shape() {
        const DESK: &str = "pen_desk_abcdefgh0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_-01";
        assert_eq!(KEY.len(), 44);
        assert!(valid_key(KEY) && !valid_key("lae_short") && !valid_key(TOKEN));
        assert!(valid_agent_token(TOKEN) && !valid_agent_token(KEY));
        assert!(valid_desktop_token(DESK) && !valid_desktop_token("pen_desk_short"));
        assert!(valid_customer_token(KEY) && valid_customer_token(DESK));
        assert!(!valid_key(&format!("lae_{}!", &KEY[4..43])));
    }

    #[test]
    fn a_masked_key_shows_lae_and_eight_characters_only() {
        let m = mask(KEY);
        assert_eq!(m, "lae_abcdefgh...");
        assert!(!m.contains("ABCDEFGHIJ"));
        assert_eq!(mask(TOKEN), "lai_abcdefgh...");
        assert_eq!(mask("pen_desk_abcdefgh0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_-01"), "pen_desk_abcdefgh...");
    }

    #[test]
    fn the_address_follows_env_then_user_file_then_default() {
        let file = Some("https://file.example/".to_string());
        assert_eq!(base_from(Some("http://127.0.0.1:8000/".into()), file.clone()).unwrap(), "http://127.0.0.1:8000");
        assert_eq!(base_from(None, file).unwrap(), "https://file.example");
        assert_eq!(base_from(Some("  ".into()), None).unwrap(), DEFAULT_URL);
        assert_eq!(base_from(None, Some("  ".into())).unwrap(), DEFAULT_URL);
    }

    #[test]
    fn plain_http_is_allowed_for_localhost_only() {
        for ok in [DEFAULT_URL, "https://notlaertes.ai/", "http://localhost", "http://localhost:8001/", "http://127.0.0.1:8000"] {
            assert!(check_url(ok).is_ok(), "{}", ok);
        }
        for bad in ["http://62-83-75-122.sslip.io", "http://evil.example:80", "http://localhost.evil.example", "http://127.0.0.1.evil.example",
                    "http://localhost@evil.example", "http://evil.example/localhost", "ftp://host.example", "host.example", "https://", "http://",
                    "https://user@host.example", "http://127.0.0.2"] {
            assert!(check_url(bad).is_err(), "{} was accepted", bad);
        }
        for lapsed in ["https://laertes.ai", "https://laertes.ai/", "https://laertes.ai./", "https://EU.Laertes.AI:8443/m"] {
            assert!(check_url(lapsed).unwrap_err().contains(DEFAULT_URL), "{}", lapsed);
            assert_eq!(base_from(None, Some(lapsed.into())).unwrap(), DEFAULT_URL, "a saved address of an older build");
        }
        let e = base_from(Some("http://evil.example".into()), None).unwrap_err();
        assert!(e.contains("https://") && e.contains("localhost"), "{}", e);
    }

    #[test]
    fn the_address_never_comes_from_the_project_config() {
        // base_url takes no Ctx: a project `.penelope/config.json` with cloud.url has no way in.
        let _: fn() -> Result<String, String> = base_url;
        let d = temp("url-file");
        let path = d.join("cloud.json");
        std::fs::write(&path, r#"{"key": "x", "url": "https://file.example/"}"#).unwrap();
        assert_eq!(read_file_url(&path).as_deref(), Some("https://file.example/"));
        std::fs::write(&path, r#"{"key": "x"}"#).unwrap();
        assert_eq!(read_file_url(&path), None);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(read_file_url(&path), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn the_key_file_is_private_and_round_trips() {
        use std::os::unix::fs::PermissionsExt;
        let d = temp("keyfile");
        let path = d.join("sub/cloud.json");
        write_key_file(&path, KEY).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(read_key_file(&path).as_deref(), Some(KEY));
        // An older file with wide rights is narrowed again.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_key_file(&path, KEY).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        // The address the user wrote into the file survives a new login.
        std::fs::write(&path, r#"{"key": "old", "url": "https://file.example"}"#).unwrap();
        write_key_file(&path, KEY).unwrap();
        assert_eq!((read_key_file(&path).as_deref(), read_file_url(&path).as_deref()), (Some(KEY), Some("https://file.example")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn login_rejects_a_malformed_key_before_any_request() {
        let d = temp("login-bad");
        let path = d.join("cloud.json");
        let e = login_with("http://127.0.0.1:1", &mut Cursor::new("not-a-key\n"), &path, false).unwrap_err();
        assert!(e.contains("not a Laertes key"), "{}", e);
        let e = login_with("http://127.0.0.1:1", &mut Cursor::new(""), &path, false).unwrap_err();
        assert!(e.contains("no key given"), "{}", e);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn login_checks_the_account_then_saves_and_never_prints_the_key() {
        let d = temp("login-ok");
        let path = d.join("cloud.json");
        let (base, seen) = crate::llm::fake::serve(vec![(200, json!({"plan": {"name": "Hosted"}}).to_string())]);
        let out = login_with(&base, &mut Cursor::new(format!("{}\n", KEY)), &path, false).unwrap();
        assert!(out.contains("lae_abcdefgh...") && !out.contains(KEY), "{}", out);
        assert_eq!(read_key_file(&path).as_deref(), Some(KEY));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].path, "/api/v1/cloud");
        assert!(seen[0].headers.contains(&format!("authorization: bearer {}", KEY.to_lowercase())), "{:?}", seen[0].headers);
        drop(seen);
        // Desktop token routes verification to /api/desktop/me.
        const DESK: &str = "pen_desk_abcdefgh0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_-01";
        let (base2, seen2) = crate::llm::fake::serve(vec![(200, json!({"email": "u@laertes.ai", "plan": {"name": "Pro"}}).to_string())]);
        let path2 = d.join("cloud-desk.json");
        let out2 = login_with(&base2, &mut Cursor::new(format!("{}\n", DESK)), &path2, false).unwrap();
        assert!(out2.contains("pen_desk_abcdefgh...") && !out2.contains(DESK), "{}", out2);
        assert_eq!(seen2.lock().unwrap()[0].path, "/api/desktop/me");
        // A refused key is not saved.
        let path2 = d.join("other.json");
        let (base, _) = crate::llm::fake::serve(vec![(401, json!({"error": "Unknown key."}).to_string())]);
        let e = login_with(&base, &mut Cursor::new(format!("{}\n", KEY)), &path2, false).unwrap_err();
        assert!(e.contains("Unknown key.") && !path2.exists(), "{}", e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn status_shows_plan_tokens_apps_instances_and_factories() {
        let v = json!({
            "plan": {"slug": "cloud-s", "name": "Cloud S", "kind": "hosted", "max_factories": 5, "monthly_tokens": 2000000, "max_apps": 3},
            "usage": {"month": "2026-12", "laertes_tokens": 1200, "limit": 2000000, "remaining": 1998800},
            "instances": [{"id": 17, "status": "running", "host": "h1.example", "vcpu": 2, "ram_gb": 4, "region": "fsn", "created_at": "2026-12-01"}],
            "factories": [{"name": "news", "profile": "research", "every": "3h", "desired": "running", "state": "armed", "runs": 4, "last_run": 0, "message": ""}]
        });
        let t = status_text(DEFAULT_URL, KEY, &v);
        for want in ["Cloud S", "apps: 3 planned", "used 1200 of 2000000", "1998800 left", " 17 ", "2 vCPU", "news", "every 3h", "armed", "lae_abcdefgh..."] {
            assert!(t.contains(want), "{} missing in\n{}", want, t);
        }
        assert!(!t.contains(KEY));
        let none = status_text("u", KEY, &json!({"plan": {"name": "Free", "max_apps": null}, "usage": {}, "instances": [], "factories": []}));
        assert!(none.contains("apps: none planned") && none.contains("none"), "{}", none);
    }

    #[test]
    fn plans_list_prices_and_apps() {
        let v = json!({"currency": "EUR", "vat_included": true, "orderable": false, "plans": [
            {"slug": "cloud-s", "name": "Cloud S", "kind": "hosted", "price_cents": 2900, "price_text": "29 EUR / month", "monthly_tokens": 2000000,
             "vcpu": 2, "ram_gb": 4, "max_factories": 5, "max_apps": 3, "desktop": false, "description": "Small.", "features": ["5 factories"]}]});
        let t = plans_text(DEFAULT_URL, &v);
        for want in ["Cloud S", "29 EUR / month incl. VAT", "apps: 3 planned", "factories: up to 5", "- 5 factories", "not open yet"] {
            assert!(t.contains(want), "{} missing in\n{}", want, t);
        }
    }

    #[test]
    fn a_hosted_body_has_one_normalized_schedule() {
        let b = new_body("news", "research", Some("3H"), None, None, "  read   the news ").unwrap();
        assert_eq!(b, json!({"name": "news", "goal": "read the news", "profile": "research", "every": "3h"}));
        let b = new_body("daily", "", None, None, Some("0 9 * * mon-fri"), "x").unwrap();
        assert_eq!(b["cron"], "0 9 * * 1-5");
        assert!(b.get("profile").is_none());
        assert!(new_body("Bad", "", Some("3h"), None, None, "x").is_err());
        assert!(new_body("a", "", None, None, None, "x").unwrap_err().contains("give one of"));
        assert!(new_body("a", "", Some("3h"), Some("09:00"), None, "x").unwrap_err().contains("give one of"));
        assert!(new_body("a", "", Some("3h"), None, None, " ").unwrap_err().contains("--goal"));
        assert!(new_body("a", "", Some("1s"), None, None, "x").is_err());
    }

    #[test]
    fn errors_of_the_backend_become_plain_messages() {
        let body = json!({"name": "a", "goal": "g", "every": "3h"});
        let (base, _) = crate::llm::fake::serve(vec![(402, json!({"error": "A hosted plan is needed."}).to_string())]);
        let e = create_remote(&base, KEY, &body).unwrap_err();
        assert!(e.starts_with("NOT created.") && e.contains("A hosted plan is needed.") && e.contains(PRICING_URL) && e.contains("penelope cloud plans"), "{}", e);
        let (base, _) = crate::llm::fake::serve(vec![(409, json!({"error": "Factory a exists."}).to_string())]);
        assert!(create_remote(&base, KEY, &body).unwrap_err().contains("Factory a exists."));
        let (base, seen) = crate::llm::fake::serve(vec![(201, json!({"name": "a", "every": "3h"}).to_string())]);
        let ok = create_remote(&base, KEY, &body).unwrap();
        assert!(ok.contains("hosted factory a created") && ok.contains("every 3h"), "{}", ok);
        assert_eq!(seen.lock().unwrap()[0].body, body);
        let e = create_remote("http://127.0.0.1:1", KEY, &body).unwrap_err();
        assert!(e.contains("cannot reach"), "{}", e);
    }

    #[test]
    fn a_change_is_a_different_goal_profile_or_schedule() {
        let f = factories::Factory { name: "n".into(), base: "solo".into(), profile: "n".into(), goal: "g".into(), every: Some("3h".into()), at: None,
                                     cron: None, armed: true,  paused: false, installed: "systemd".into(), created: 0, runs: 0, last_run: 0, last_result: String::new(),
                                     context_note: String::new(), attach_graph: true, server_target: None,
                                     workflow_script: None, webhook_trigger: None };
        let same: Schedule = (Some("3h".into()), None, None);
        assert!(!changed(&f, "g", "solo", &same));
        assert!(changed(&f, "other", "solo", &same));
        assert!(changed(&f, "g", "research", &same));
        assert!(changed(&f, "g", "solo", &(Some("4h".into()), None, None)));
        assert!(changed(&f, "g", "solo", &(None, Some("09:00".into()), None)));
    }

    #[test]
    fn a_remote_factory_with_two_schedules_is_reported_failed() {
        let d = temp("apply-bad");
        let ctx = Ctx { root: d.join(".penelope"), cfg: json!({}) };
        let remote = vec![json!({"name": "both", "goal": "g", "every": "3h", "at": "09:00", "desired": "running"}),
                          json!({"name": "Bad Name", "goal": "g", "every": "3h", "desired": "running"})];
        let report = apply(&ctx, &remote);
        assert_eq!(report[0]["state"], "failed");
        assert!(report[0]["message"].as_str().unwrap().contains("exactly one"), "{}", report[0]);
        assert_eq!(report[1]["state"], "failed");
        // Deleting something that was never here is a removal with nothing to do.
        let report = apply(&ctx, &[json!({"name": "ghost", "goal": "g", "desired": "deleted"})]);
        assert_eq!(report[0]["state"], "removed");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn slash_sends_login_to_a_terminal_and_the_agent_to_the_server() {
        let ctx = Ctx { root: PathBuf::from("/nonexistent/.penelope"), cfg: json!({}) };
        assert!(slash(&ctx, "login").unwrap().contains("penelope cloud login"));
        assert!(slash(&ctx, "agent").unwrap().contains("hosted server"));
        assert!(slash(&ctx, "help").unwrap().contains("penelope cloud status"));
        assert!(cli(&ctx, &["bogus".to_string()]).is_err());
    }

    #[test]
    fn worker_sync_applies_hosted_agents_and_hosted_apps() {
        let d = temp("ag-app");
        let ctx = crate::config::load(&d.join(".penelope"));
        let ag_rep = apply_agents(&ctx, &[json!({
            "name": "researcher", "role": "worker", "thinking": "high",
            "virtual_desktop": true, "email": "researcher@agents.laertes.cloud",
            "mail_access": "inbound", "desired": "running"
        })]);
        assert_eq!(ag_rep.len(), 1);
        assert_eq!(ag_rep[0]["name"], "researcher");
        assert_eq!(ag_rep[0]["state"], "running");
        assert!(d.join(".penelope/agents/desktops/researcher/profile").is_dir());
        assert_eq!(crate::agents::rows_json(&ctx)["active"][0]["execution_host"], "hosted");

        let app_rep = apply_apps(&ctx, &[json!({
            "name": "project-pulse", "source": "https://example.com/pulse.git",
            "entry": "index.html", "desired": "running"
        })]);
        assert_eq!(app_rep.len(), 1);
        assert_eq!(app_rep[0]["name"], "project-pulse");
        assert_eq!(app_rep[0]["state"], "running");
        assert!(d.join(".penelope/apps/project-pulse/.penelope-hosted.json").is_file());

        let del_rep = apply_apps(&ctx, &[json!({"name": "project-pulse", "desired": "deleted"})]);
        assert_eq!(del_rep[0]["state"], "removed");
        assert!(!d.join(".penelope/apps/project-pulse").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_site_follows_the_choice_of_the_person_and_never_the_lapsed_domain() {
        assert_eq!(site_url_from(None, None, None, Some("https://evil.example"), None, None, false), DEFAULT_URL);
        assert_eq!(site_url_from(None, None, None, Some("https://evil.example"), None, None, true), "https://evil.example");
        assert_eq!(site_url_from(Some("http://127.0.0.1:8000/"), Some("https://site.example".into()), None, None, None, None, false), "http://127.0.0.1:8000");
        let old = Some("https://laertes.ai");
        assert_eq!(site_url_from(old, None, None, old, old, old.map(str::to_string), true), DEFAULT_URL);
    }

    #[test]
    fn the_server_says_whether_an_account_may_use_penelope() {
        let token = "pen_desk_0123456789abcdef0123456789abcdef01234567";
        let me = |access: Value| (200, json!({"email": "a@example.test", "plan": {"name": "Free"}, "access": access}).to_string());
        let (base, seen) = crate::llm::fake::serve(vec![
            me(json!({"state": "open", "reason": "released"})),
            me(json!({"state": "locked"})),
            me(Value::Null),
            (401, json!({"error": "invalid_token"}).to_string()),
            (503, "{}".to_string()),
        ]);
        let (session, open) = account_access(&base, token).unwrap();
        assert_eq!((session.email.as_str(), session.plan.as_str(), open), ("a@example.test", "Free", true));
        assert!(!account_access(&base, token).unwrap().1);
        assert!(!account_access(&base, token).unwrap().1, "an answer without access is no permission");
        assert_eq!(account_access(&base, token), Err(AccessError::SignedOut));
        assert!(matches!(account_access(&base, token), Err(AccessError::Failed(e)) if e.contains("503")));
        assert!(matches!(account_access("https://laertes.ai", token), Err(AccessError::Failed(_))), "the token never goes to the lapsed domain");
        let seen = seen.lock().unwrap();
        assert_eq!((seen.len(), seen[0].path.as_str()), (5, "/api/desktop/me"));
        assert!(seen[0].headers.contains(&format!("authorization: bearer {}", token)));
    }

    #[test]
    fn oauth_pkce_loopback_exchanges_code_and_writes_no_secret_to_config() {
        let d = temp("oauth-pkce");
        let home_dir = d.join("penelope-home");
        let key_path = d.join("cloud.json");
        let mut ctx = crate::config::load(&d.join(".penelope"));
        let fake_token = "pen_desk_0123456789abcdef0123456789abcdef01234567";
        let (base, seen) = crate::llm::fake::serve(vec![
            (200, json!({
                "access_token": fake_token,
                "token_type": "Bearer",
                "user": {"email": "rene@laertes.ai", "role": "owner"},
                "plan": {"slug": "pro", "name": "Pro"}
            }).to_string()),
            (200, json!({
                "email": "rene@laertes.ai",
                "plan": {"slug": "pro", "name": "Pro"},
                "expires_at": "2027-01-01T00:00:00Z"
            }).to_string()),
        ]);

        let session = login_oauth_with(
            &home_dir,
            &key_path,
            &mut ctx,
            &base,
            std::time::Duration::from_secs(5),
            None,
            false,
            &|auth_url| {
                let (_, query) = auth_url.split_once('?').ok_or("missing query")?;
                let params = crate::mcpauth::parse_query(query);
                let redir = crate::mcpauth::query_value(&params, "redirect_uri").ok_or("missing redirect_uri")?.to_string();
                let state = crate::mcpauth::query_value(&params, "state").ok_or("missing state")?.to_string();
                let challenge = crate::mcpauth::query_value(&params, "code_challenge").unwrap_or("").to_string();
                assert!(!challenge.is_empty());
                assert_eq!(crate::mcpauth::query_value(&params, "code_challenge_method"), Some("S256"));
                std::thread::spawn(move || {
                    let _ = crate::net::agent(5).get(&format!("{}?code=oauth_code_123&state={}", redir, state)).call();
                });
                Ok(())
            },
            |_| {},
        ).unwrap();

        assert_eq!(session.email, "rene@laertes.ai");
        assert_eq!(session.plan, "Pro");
        assert_eq!(read_key_file(&key_path).as_deref(), Some(fake_token));
        assert_eq!(read_file_url(&key_path).as_deref(), Some(base.as_str()));

        let home_cfg = std::fs::read_to_string(home_dir.join("config.json")).unwrap();
        assert!(!home_cfg.contains(fake_token), "config.json must never hold secrets");
        assert!(!home_cfg.contains("pen_desk_"));
        assert!(home_cfg.contains("rene@laertes.ai"));
        let saved: Value = serde_json::from_str(&home_cfg).unwrap();
        assert_eq!(saved["onboarding"]["account"], "connected");
        assert_eq!(saved["onboarding"]["access"], "", "every sign-in asks for the access again");

        let reqs = seen.lock().unwrap();
        assert_eq!(reqs[0].path, "/api/desktop/oauth/token");
        assert_eq!(reqs[0].body["grant_type"], "authorization_code");
        assert_eq!(reqs[0].body["code"], "oauth_code_123");
        assert!(reqs[0].body["code_verifier"].as_str().map(|s| s.len() >= 43).unwrap_or(false));
        drop(reqs);

        let verified = verify_token_at(&base, fake_token).unwrap();
        assert_eq!(verified.email, "rene@laertes.ai");
        assert_eq!(verified.plan, "Pro");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn self_hosted_site_matches_exact_https_origin_only() {
        let site = Some("https://62-83-75-122.sslip.io");
        assert!(is_self_hosted_with("https://62-83-75-122.sslip.io", site));
        assert!(is_self_hosted_with("https://62-83-75-122.sslip.io/api/v1/cloud/pc/heartbeat", site));
        assert!(is_self_hosted_with("https://62-83-75-122.sslip.io:443", site));
        assert!(!is_self_hosted_with("http://62-83-75-122.sslip.io", site));
        assert!(!is_self_hosted_with("https://62-83-75-122.sslip.io:8443", site));
        assert!(!is_self_hosted_with("https://evil.62-83-75-122.sslip.io", site));
        assert!(!is_self_hosted_with("https://62-83-75-122.sslip.io.evil.example", site));
        assert!(!is_self_hosted_with("https://a@62-83-75-122.sslip.io", site));
        assert!(!is_self_hosted_with("https://62-83-75-122.sslip.io", None));
        assert!(!is_self_hosted_with("https://62-83-75-122.sslip.io", Some("")));
        assert!(!is_self_hosted_with("https://62-83-75-122.sslip.io", Some("http://62-83-75-122.sslip.io")));
        assert!(!is_self_hosted_with("https://62-83-75-122.sslip.io", Some("https://62-83-75-122.sslip.io/sub")));
        assert!(!is_self_hosted_with("https://62-83-75-122.sslip.io", Some("https://62-83-75-122.sslip.io/?x=1")));
    }

    #[test]
    fn trusted_host_enforces_https_for_laertes_and_rejects_userinfo() {
        assert!(trusted_host(DEFAULT_URL));
        assert!(trusted_host(MESSAGES_API_URL));
        assert!(trusted_host("http://localhost:8000"));
        assert!(trusted_host("https://127.0.0.1:8443"));
        assert!(trusted_host("http://[::1]:8000"));

        assert!(!trusted_host_with_dev("http://localhost:8000", false));
        assert!(!trusted_host_with_dev("http://127.0.0.1:8000", false));
        assert!(!trusted_host_with_dev("http://[::1]:8000", false));
        assert!(trusted_host_with_dev(DEFAULT_URL, false));

        assert!(!trusted_host("http://62-83-75-122.sslip.io"));
        assert!(!trusted_host("https://1-2-3-4.62-83-75-122.sslip.io"));
        assert!(!trusted_host("https://user@62-83-75-122.sslip.io"));
        assert!(!trusted_host("https://laertes.ai"));
        assert!(!trusted_host("https://eu.laertes.ai"));
        assert!(!trusted_host("http://user@localhost:8000"));
        assert!(!trusted_host("https://evil.example"));
    }

    #[test]
    fn hard_refusal_covers_451_and_policy_limit_codes_and_gateway_key_reads_auth() {
        let _g = switch_test::set(true, None);
        let url = format!("{}/v1/chat/completions", MESSAGES_API_URL);
        assert_eq!(
            hard_refusal(&url, 451, None, r#"{"error":{"message":"eu only"}}"#).as_deref(),
            Some("eu only")
        );
        for code in ["region_policy_blocked", "key_limit", "plan_not_configured", "byok_not_allowed"] {
            let body = json!({"error": {"code": code, "message": format!("blocked:{code}")}}).to_string();
            assert_eq!(
                hard_refusal(&url, 403, None, &body).as_deref(),
                Some(format!("blocked:{code}").as_str())
            );
        }
        let tok = "pen_desk_0123456789abcdef0123456789abcdef0123456789ab";
        assert_eq!(
            gateway_key_from_all(None, None, Some(tok.into()), None, None).as_deref(),
            Some(tok)
        );
    }

    #[test]
    fn resource_verbs_reject_path_injection_and_logout_clears_laertes_auth() {
        let _g = switch_test::set(true, None);
        let d = temp("verb-logout");
        let ctx = crate::config::load(&d.join(".penelope"));
        for bad in ["", ".", "..", "a/b", "a\\b", "a..b", "a?x=1", "a#frag", "a b"] {
            assert!(factory_verb(&ctx, "stop", bad).is_err(), "factory_verb accepted {:?}", bad);
            assert!(agent_verb(&ctx, "stop", bad).is_err(), "agent_verb accepted {:?}", bad);
            assert!(app_verb(&ctx, "stop", bad).is_err(), "app_verb accepted {:?}", bad);
        }

        let auth_path = d.join("auth.json");
        std::fs::write(
            &auth_path,
            json!({
                "keys": {"laertes": "pen_desk_test_logout_token"},
                "providers": {"laertes": {"store": "file"}}
            })
            .to_string(),
        )
        .unwrap();
        let home_dir = d.join("home");
        std::fs::create_dir_all(&home_dir).unwrap();
        std::env::set_var("PENELOPE_HOME", &home_dir);
        std::env::set_var("PENELOPE_AUTH_FILE", &auth_path);
        assert_eq!(crate::auth::get("laertes"), "pen_desk_test_logout_token");
        let msg = logout().unwrap();
        assert!(msg.contains("no key file"), "{}", msg);
        assert_eq!(crate::auth::get("laertes"), "");
        assert!(!crate::auth::has("laertes"));
        std::env::remove_var("PENELOPE_AUTH_FILE");
        std::env::remove_var("PENELOPE_HOME");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn the_terminal_names_the_profile_and_never_the_address() {
        let body = json!({"email": "ann.meier@example.test", "plan": {"name": "Free"}, "profile": {"display_name": "Ann"}});
        let named = parse_account_session(&body, DEFAULT_URL);
        let bare = parse_account_session(&json!({"email": "ann.meier@example.test"}), DEFAULT_URL);
        for (session, who) in [(named, "Ann"), (bare, "Dein Profil")] {
            let line = signed_in_line(&session, Lang::De);
            assert!(line.contains(who), "{line}");
            assert!(!line.contains("ann.meier"), "{line}");
        }
    }
}
