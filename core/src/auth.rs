//! Login for Claude and the API providers.
//!
//! Claude uses the official `claude auth login`; Penelope reads the status and never keeps the OAuth token itself.
//! Every other provider takes an API key. The key goes to the Secret Service (`secret-tool`) when this desktop has one,
//! else to `~/.penelope/auth.json` with mode 0600. The settings file only ever holds the name of the environment
//! variable, never a key. A key is printed nowhere: status says `stored`, not what is stored.
//!
//! If `OPENAI_API_KEY` (or the variable of the provider) is set, that value wins over the stored one, so a shell can
//! override a login for one session.

use crate::config::Ctx;
use crate::i18n::pick;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn home() -> PathBuf {
    crate::platform::home()
}

/// The file that holds the fallback keys and the index of keyring entries.
pub fn auth_file() -> PathBuf {
    match std::env::var("PENELOPE_AUTH_FILE").ok().filter(|p| !p.trim().is_empty()) {
        Some(p) => PathBuf::from(p),
        None => home().join(".penelope").join("auth.json"),
    }
}

fn read_file(path: &std::path::Path) -> Value {
    fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"keys": {}, "providers": {}}))
}

fn write_file(path: &std::path::Path, value: &Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    }
    fs::write(path, serde_json::to_string_pretty(value).unwrap()).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn secret(args: &[&str], stdin: Option<&str>) -> Option<String> {
    if crate::config::which("secret-tool").is_none() {
        return None;
    }
    let mut child = Command::new("secret-tool").args(args).stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    if let Some(text) = stdin {
        use std::io::Write;
        child.stdin.take()?.write_all(text.as_bytes()).ok()?;
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn keyring_get(provider: &str) -> Option<String> {
    secret(&["lookup", "service", "penelope", "provider", provider], None).filter(|s| !s.is_empty())
}

fn keyring_store(provider: &str, key: &str) -> bool {
    secret(&["store", "--label", &format!("Penelope {}", provider), "service", "penelope", "provider", provider], Some(key)).is_some()
}

fn keyring_remove(provider: &str) -> bool {
    secret(&["clear", "service", "penelope", "provider", provider], None).is_some()
}

fn auth_cache() -> &'static std::sync::Mutex<std::collections::HashMap<(PathBuf, String), String>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<(PathBuf, String), String>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn claude_status_cache() -> &'static std::sync::Mutex<Option<(std::time::Instant, String)>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<(std::time::Instant, String)>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

/// Invalidates the cached `claude auth status` string after login or logout.
pub fn invalidate_claude_status() {
    if let Ok(mut guard) = claude_status_cache().lock() {
        *guard = None;
    }
}

fn invalidate_auth_cache(path: &std::path::Path, provider: &str) {
    if let Ok(mut guard) = auth_cache().lock() {
        guard.remove(&(path.to_path_buf(), provider.to_string()));
    }
}

/// The stored key of a provider, from the keyring if its index says so, else from the file. Empty when none is stored.
pub fn get(provider: &str) -> String {
    let path = auth_file();
    let key_id = (path.clone(), provider.to_string());
    if let Ok(guard) = auth_cache().lock() {
        if let Some(cached) = guard.get(&key_id) {
            return cached.clone();
        }
    }
    let v = read_file(&path);
    let val = match v["providers"][provider]["store"].as_str() {
        Some("keyring") => keyring_get(provider).unwrap_or_default(),
        Some("file") => v["keys"][provider].as_str().unwrap_or("").to_string(),
        _ => String::new(),
    };
    if let Ok(mut guard) = auth_cache().lock() {
        guard.insert(key_id, val.clone());
    }
    val
}

/// True when the index says a key is stored for this provider. It does not ask the keyring, so a status page stays
/// fast; `get` does the real lookup when a request needs the key.
pub fn has(provider: &str) -> bool {
    let v = read_file(&auth_file());
    matches!(v["providers"][provider]["store"].as_str(), Some("keyring") | Some("file"))
}

/// Stores one key. The keyring is tried first; a desktop without one gets the file with mode 0600.
pub fn store(provider: &str, key: &str) -> Result<&'static str, String> {
    if key.trim().len() < 8 {
        return Err("NOT stored. The key is shorter than 8 characters.".to_string());
    }
    let path = auth_file();
    let mut v = read_file(&path);
    if keyring_store(provider, key.trim()) {
        if let Some(keys) = v["keys"].as_object_mut() {
            keys.remove(provider);
        }
        v["providers"][provider] = json!({"store": "keyring", "at": crate::sessions::stamp(now())});
        write_file(&path, &v)?;
        invalidate_auth_cache(&path, provider);
        return Ok("the Secret Service");
    }
    v["keys"][provider] = json!(key.trim());
    v["providers"][provider] = json!({"store": "file", "at": crate::sessions::stamp(now())});
    write_file(&path, &v)?;
    invalidate_auth_cache(&path, provider);
    Ok("the file ~/.penelope/auth.json (mode 0600)")
}

/// Removes one stored key from both stores.
pub fn remove(provider: &str) -> String {
    let path = auth_file();
    let mut v = read_file(&path);
    let had = has(provider);
    if let Some(keys) = v["keys"].as_object_mut() {
        keys.remove(provider);
    }
    if let Some(providers) = v["providers"].as_object_mut() {
        providers.remove(provider);
    }
    let _ = write_file(&path, &v);
    let _ = keyring_remove(provider);
    invalidate_auth_cache(&path, provider);
    if had { format!("{}: the stored key is removed", provider) } else { format!("{}: no stored key", provider) }
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The status of the Claude command as one line without the e-mail address (cached 60s outside tests).
pub fn claude_status() -> String {
    if !cfg!(test) {
        if let Ok(guard) = claude_status_cache().lock() {
            if let Some((at, ref text)) = *guard {
                if at.elapsed() < std::time::Duration::from_secs(60) {
                    return text.clone();
                }
            }
        }
    }
    let text = match Command::new("claude").args(["auth", "status", "--json"]).output() {
        Ok(o) => {
            let raw = String::from_utf8_lossy(&o.stdout);
            let v: Value = serde_json::from_str(raw.trim()).unwrap_or(Value::Null);
            if v["loggedIn"].as_bool().unwrap_or(false) {
                format!("claude: signed in via {}{}", v["authMethod"].as_str().unwrap_or("account"),
                        v["subscriptionType"].as_str().map(|s| format!(" ({})", s)).unwrap_or_default())
            } else if o.status.success() {
                "claude: not signed in. Run: penelope login claude".to_string()
            } else {
                "claude: the status could not be read".to_string()
            }
        }
        Err(_) => "claude: the claude command is not on the PATH".to_string(),
    };
    if !cfg!(test) {
        if let Ok(mut guard) = claude_status_cache().lock() {
            *guard = Some((std::time::Instant::now(), text.clone()));
        }
    }
    text
}

fn read_secret(prompt: &str) -> Result<String, String> {
    print!("{}", prompt);
    let _ = std::io::stdout().flush();
    let stdin = std::io::stdin();
    let hidden = stdin.is_terminal() && cfg!(unix);
    if hidden {
        let _ = Command::new("stty").arg("-echo").status();
    }
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if hidden {
        let _ = Command::new("stty").arg("echo").status();
        println!();
    }
    read.map_err(|e| e.to_string())?;
    let key = line.trim().to_string();
    if key.is_empty() {
        return Err("NOT stored. No key was typed.".to_string());
    }
    Ok(key)
}

/// `penelope login [provider]` and `/login`. `claude` runs the official login; every other name takes an API key.
pub fn login(provider: &str) -> Result<String, String> {
    let name = if provider.trim().is_empty() {
        // The main model decides which login is meant.
        String::new()
    } else {
        provider.trim().to_lowercase()
    };
    let name = if name.is_empty() {
        let ctx = crate::config::load(&crate::config::find_root(None));
        crate::providers::of(&ctx.cfg["main"]).map(|p| p.name).unwrap_or("claude-cli").to_string()
    } else {
        name
    };
    if name == "claude" || name == "claude-cli" {
        let status = Command::new("claude").args(["auth", "login"]).status().map_err(|e| format!("cannot start the claude command: {}", e))?;
        invalidate_claude_status();
        if !status.success() {
            return Err(format!("the claude login ended with {}", status));
        }
        return Ok(claude_status());
    }
    if let Some((_, env)) = crate::search::SEARCH_KEYS.iter().find(|(n, _)| *n == name) {
        let key = read_secret(&format!("{}: paste the API key (it is not shown): ", name))?;
        let store = store(&name, &key)?;
        return Ok(format!("{}: search key stored in {}. A search reads it when {} is not set.", name, store, env));
    }
    let Some(p) = crate::providers::get(&name) else {
        return Err(format!("NOT logged in. No provider {} in the table and no search key. penelope providers lists the names.", name));
    };
    if p.kind == "laertes" {
        let root = crate::config::find_root(None);
        let mut ctx = crate::config::load(&root);
        let lang = crate::i18n::of(&ctx.cfg);
        let no_browser = std::env::var("NO_BROWSER").ok().map(|v| matches!(v.trim(), "1" | "true" | "yes")).unwrap_or(false);
        let linux_headless = cfg!(target_os = "linux")
            && std::env::var("DISPLAY").ok().map(|v| v.trim().is_empty()).unwrap_or(true)
            && std::env::var("WAYLAND_DISPLAY").ok().map(|v| v.trim().is_empty()).unwrap_or(true);
        let session = if no_browser || linux_headless {
            crate::cloud::login_device_account(
                &mut ctx,
                None,
                None,
                |uri, code| {
                    let (open, enter) = pick(lang, ("Open in your browser", "Device code"), ("Im Browser öffnen", "Gerätecode"),
                                             ("Abre en el navegador", "Código de dispositivo"));
                    eprintln!("{}: {}\n{}: {}", open, uri, enter, code);
                },
                || {},
            )?
        } else {
            crate::cloud::login_oauth(&mut ctx, None, std::time::Duration::from_secs(300), None, |step| match step {
                crate::cloud::LoginStep::OpeningBrowser { authorize_url } => {
                    let line = pick(lang, "the browser opens for the sign-in", "Browser öffnet sich für die Anmeldung", "el navegador se abre para iniciar sesión");
                    eprintln!("laertes: {}:\n{}", line, authorize_url);
                }
                crate::cloud::LoginStep::WaitingForBrowser => {
                    eprintln!("laertes: {}", pick(lang, "waiting for confirmation in the browser …", "warte auf Bestätigung im Browser …", "esperando la confirmación en el navegador …"));
                }
                crate::cloud::LoginStep::ExchangingCode => {
                    eprintln!("laertes: {}", pick(lang, "exchanging the code for a session token …", "tausche Code gegen Sitzungs-Token …", "cambiando el código por un token de sesión …"));
                }
                _ => {}
            })?
        };
        return Ok(crate::cloud::signed_in_line(&session, lang));
    }
    if p.key_env.is_empty() {
        return Err(format!("{} takes no API key.", p.name));
    }
    let key = read_secret(&format!("{}: paste the API key (it is not shown): ", p.name))?;
    let store = store(p.name, &key)?;
    Ok(format!("{}: key stored in {}. A request reads it from there when {} is not set.", p.name, store, p.key_env))
}

/// One live check of a model setting. It never prints the key; it says what the provider answered.
fn verify_one(ctx: &Ctx, role: &str) -> String {
    let m = &ctx.cfg[role];
    let model = m["model"].as_str().unwrap_or("?");
    let kind = m["kind"].as_str().unwrap_or("claude-cli");
    let provider = crate::providers::of(m);
    let name = provider.map(|p| p.name).unwrap_or("an address outside the table");
    let started = std::time::Instant::now();
    if kind == "claude-cli" {
        let status = claude_status();
        let ok = status.starts_with("claude: signed in");
        return format!("{}: {} — {} · {}", role, if ok { "ok" } else { "FAIL" }, status, elapsed(started));
    }
    if kind == "laertes" {
        if m["family"].as_str().map(|f| !f.is_empty()).unwrap_or(false) {
            return format!("{}: FAIL — {} / {} · a Laertes family is in training and cannot answer yet", role, name, model);
        }
        return match crate::cloud::verify_laertes_token(ctx) {
            Ok(session) => format!("{}: ok — {} / {} ({} · {}) · {}", role, name, model, session.email, session.plan, elapsed(started)),
            Err(e) => format!("{}: FAIL — {} / {} · {}", role, name, model, e),
        };
    }
    let env = m["api_key_env"].as_str().filter(|s| !s.is_empty()).or_else(|| provider.map(|p| p.key_env)).unwrap_or("");
    let resolved;
    let m = if crate::providers::is_gateway(m) {
        match crate::providers::gateway_setting(m) {
            Ok(v) => { resolved = v; &resolved }
            Err(e) => return format!("{}: FAIL — {} / {} · {}", role, name, model, e),
        }
    } else { m };
    let key = if crate::providers::is_gateway(m) { crate::providers::key(m) }
        else { std::env::var(env).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| get(name)) };
    if key.is_empty() && !(provider.map(|p| p.key_optional).unwrap_or(false) || model.starts_with("local")) {
        return format!("{}: FAIL — {} / {} · no key in {}", role, name, model, if env.is_empty() { "the environment" } else { env });
    }
    let base = m["base_url"].as_str().filter(|b| !b.is_empty()).or_else(|| provider.map(|p| p.base)).unwrap_or("");
    if base.is_empty() {
        return format!("{}: FAIL — {} / {} · no address", role, name, model);
    }
    let base = base.trim_end_matches('/');
    let result = if kind == "anthropic" { verify_anthropic(base, model, &key) } else { verify_openai(base, model, &key) };
    match result {
        Ok(detail) => format!("{}: ok — {} / {} · {} · {}", role, name, model, detail, elapsed(started)),
        Err(e) => format!("{}: FAIL — {} / {} · {} · {}", role, name, model, e, elapsed(started)),
    }
}

fn elapsed(start: std::time::Instant) -> String {
    format!("{} ms", start.elapsed().as_millis())
}

fn verify_openai(base: &str, _model: &str, key: &str) -> Result<String, String> {
    let mut request = crate::net::agent(15).get(&format!("{}/models", base));
    if !key.is_empty() {
        request = request.set("Authorization", &format!("Bearer {}", key));
    }
    match request.call() {
        Ok(response) if response.status() == 200 => {
            let value: Value = response.into_json().unwrap_or(Value::Null);
            let count = value["data"].as_array().map(|a| a.len()).unwrap_or(0);
            Ok(if count > 0 { format!("{} models listed", count) } else { "key accepted".to_string() })
        }
        Ok(response) => Err(format!("the provider answered HTTP {}", response.status())),
        Err(ureq::Error::Status(404 | 405, _)) => verify_openai_chat(base, _model, key),
        Err(ureq::Error::Status(code, _)) => Err(format!("the provider answered HTTP {}", code)),
        Err(e) => Err(format!("no answer: {}", e)),
    }
}

fn verify_openai_chat(base: &str, model: &str, key: &str) -> Result<String, String> {
    let mut request = crate::net::agent(20).post(&format!("{}/chat/completions", base));
    if !key.is_empty() {
        request = request.set("Authorization", &format!("Bearer {}", key));
    }
    match request.send_json(serde_json::json!({"model": model, "messages": [{"role": "user", "content": "ping"}], "max_tokens": 1})) {
        Ok(_) => Ok("the model answered a one-token ping".to_string()),
        Err(ureq::Error::Status(code, _)) => Err(format!("the model endpoint answered HTTP {}", code)),
        Err(e) => Err(format!("no answer: {}", e)),
    }
}

fn verify_anthropic(base: &str, _model: &str, key: &str) -> Result<String, String> {
    let response = crate::net::agent(15).get(&format!("{}/v1/models", base))
        .set("x-api-key", key).set("anthropic-version", "2023-06-01").call();
    match response {
        Ok(response) if response.status() == 200 => {
            let value: Value = response.into_json().unwrap_or(Value::Null);
            let count = value["data"].as_array().map(|a| a.len()).unwrap_or(0);
            Ok(if count > 0 { format!("{} models listed", count) } else { "key accepted".to_string() })
        }
        Ok(response) => Err(format!("the provider answered HTTP {}", response.status())),
        Err(ureq::Error::Status(404 | 405, _)) => verify_anthropic_chat(base, _model, key),
        Err(ureq::Error::Status(code, _)) => Err(format!("the provider answered HTTP {}", code)),
        Err(e) => Err(format!("no answer: {}", e)),
    }
}

fn verify_anthropic_chat(base: &str, model: &str, key: &str) -> Result<String, String> {
    let body = serde_json::json!({"model": model, "max_tokens": 1, "messages": [{"role": "user", "content": "ping"}]});
    match crate::net::agent(20).post(&format!("{}/v1/messages", base))
        .set("x-api-key", key).set("anthropic-version", "2023-06-01").send_json(body) {
        Ok(_) => Ok("the model answered a one-token ping".to_string()),
        Err(ureq::Error::Status(code, _)) => Err(format!("the model endpoint answered HTTP {}", code)),
        Err(e) => Err(format!("no answer: {}", e)),
    }
}

/// `penelope auth verify [main|weak|scout]`: one real request per model setting. It verifies the login, not the bill.
pub fn verify(ctx: &Ctx, only: Option<&str>) -> String {
    let all = matches!(only.map(str::trim), Some("--all") | Some("all"));
    let roles: Vec<&str> = match only.map(str::trim).filter(|s| !s.is_empty()) {
        Some(role @ ("main" | "weak" | "scout")) => vec![role],
        Some("--all") | Some("all") | None => vec!["main", "weak", "scout"],
        Some(other) => return format!("verify takes main, weak, scout or --all, not {}", other),
    };
    let mut out = format!("{} \n", claude_status());
    for role in roles {
        out.push_str(&verify_one(ctx, role));
        out.push('\n');
    }
    if all {
        out.push_str("search and reader keys\n");
        for (name, env) in crate::search::SEARCH_KEYS {
            let present = std::env::var(env).ok().filter(|v| !v.trim().is_empty()).is_some() || has(name);
            out.push_str(&format!(" {}: {}\n", name, if present { "key set" } else { "no key (penelope login NAME stores it)" }));
        }
        out.push('\n');
    }
    out.push_str("\nA verify call uses the Claude auth status, or asks an HTTP provider for its model list (a one-token ping when there is no list). It sends no prompt of yours.\n");
    out
}

/// `penelope auth [status]` and `/login` without a provider: Claude, the stored keys and the keys of the environment.
pub fn status(ctx: &Ctx) -> String {
    let mut out = format!("{} \n", claude_status());
    let path = auth_file();
    out.push_str(&format!("auth file: {}\n\n", crate::files::show(&path)));
    out.push_str(&format!("{:<14} {:<12} {:<24} {}\n", "provider", "key", "variable", "address"));
    let active_name = crate::providers::of(&ctx.cfg["main"]).map(|x| x.name).unwrap_or("");
    let mut configured = Vec::new();
    let mut others = Vec::new();
    for p in crate::providers::TABLE.iter().filter(|p| !p.key_env.is_empty()) {
        let env = crate::providers::key_state(p.key_env, p.key_optional);
        let stored = has(p.name);
        let state = if env == "key set" { "env set" } else if stored { "stored" } else { "no key" };
        let is_active = p.name == active_name;
        let mark = if is_active { "*" } else { " " };
        let addr = if p.base.is_empty() { "-" } else { p.base };
        let line = format!("{}{:<13} {:<12} {:<24} {}\n", mark, p.name, state, p.key_env, addr);
        if is_active || state != "no key" {
            configured.push(line);
        } else {
            others.push(line);
        }
    }
    for line in &configured { out.push_str(line); }
    if !configured.is_empty() && !others.is_empty() {
        out.push_str(&format!("{}\n", "-".repeat(66)));
    }
    for line in &others { out.push_str(line); }
    out.push_str("\nsearch and reader keys\n");
    for (name, env) in crate::search::SEARCH_KEYS {
        let state = if std::env::var(env).ok().filter(|v| !v.trim().is_empty()).is_some() { "env set" }
                    else if has(name) { "stored" } else { "no key" };
        out.push_str(&format!(" {:<12} {:<10} {}\n", name, state, env));
    }
    out.push_str("\nlogin: penelope login NAME · remove: penelope logout NAME\n");
    out
}

/// The fallback file functions, tested without touching the home of the person.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_stored_and_read_back_from_the_file() {
        let path = std::env::temp_dir().join(format!("penelope-auth-{}.json", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut v = read_file(&path);
        v["keys"]["groq"] = json!("test-key-0123456789");
        v["providers"]["groq"] = json!({"store": "file"});
        write_file(&path, &v).unwrap();
        assert!(path.is_file());
        let back = read_file(&path);
        assert_eq!(back["keys"]["groq"], "test-key-0123456789");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("test-key"));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn verify_names_the_provider_answer_and_never_prints_the_key() {
        let (address, _seen) = crate::llm::fake::serve(vec![(200, serde_json::json!({"data": [{"id": "a"}, {"id": "b"}]}).to_string())]);
        let dir = std::env::temp_dir().join(format!("penelope-auth-verify-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        std::env::set_var("PENELOPE_VERIFY_TEST_KEY", "secret-verify-key");
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["main"] = serde_json::json!({"kind": "openai", "model": "test-model", "base_url": address, "api_key_env": "PENELOPE_VERIFY_TEST_KEY"});
        let said = verify_one(&ctx, "main");
        assert!(said.starts_with("main: ok"), "{}", said);
        assert!(said.contains("2 models") && !said.contains("secret-verify-key"), "{}", said);
        std::env::remove_var("PENELOPE_VERIFY_TEST_KEY");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_all_lists_the_search_and_reader_key_states() {
        let dir = std::env::temp_dir().join(format!("penelope-auth-verify-all-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        std::env::set_var("PENELOPE_VERIFY_ALL_TEST_TAVILY", "tavily-test-key-0123456789");
        std::env::set_var("TAVILY_API_KEY", "tavily-test-key-0123456789");
        let said = verify(&ctx, Some("--all"));
        assert!(said.contains("search and reader keys"), "{}", said);
        assert!(said.contains("tavily: key set"), "{}", said);
        assert!(!said.contains("tavily-test-key-0123456789"), "no key value is printed: {}", said);
        std::env::remove_var("TAVILY_API_KEY");
        std::env::remove_var("PENELOPE_VERIFY_ALL_TEST_TAVILY");
        let _ = fs::remove_dir_all(&dir);
    }
}
