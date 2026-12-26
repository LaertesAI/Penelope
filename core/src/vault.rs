//! Two-layer Markdown Site-Vault + Encrypted Credential Store.
//!
//! Layer 1 (`~/.penelope/vault/sites/<slug>.md` + `~/.penelope/vault/index.md`):
//!   Human-editable, Obsidian-compatible site playbooks readable by Blobs via `vault_list`,
//!   `vault_read`, and `vault_note`. Contains ZERO plaintext secrets — only typed references
//!   like `vault:<slug>.<field>`.
//!
//! Layer 2 (`~/.penelope/policy-vault/credentials.enc`, mode `0600`):
//!   Authenticated ChaCha20-Poly1305 encrypted secret store inside `policy-vault/` (blocked by
//!   `policy::is_path_blocked`). Master key is stored in the Linux OS keyring via `secret-tool`
//!   when available, with a `0600` local key fallback in `policy-vault/vault.key`.
//!
//! Origin-Binding:
//!   `resolve_secret_for_origin(slug, field, current_origin)` verifies that the authoritative
//!   CDP host of `current_origin` matches `allowed_hosts` in `<slug>.md` before decrypting.

use crate::config::Ctx;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const AAD_LABEL: &[u8] = b"penelope-vault-v1";
const KEYRING_SERVICE: &str = "penelope-vault";
const KEYRING_ACCOUNT: &str = "master-key";

/// Parsed representation of a Layer-1 site playbook (`~/.penelope/vault/sites/<slug>.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteDoc {
    pub site: String,
    pub display_name: String,
    pub base_url: String,
    pub login_url: String,
    pub allowed_hosts: Vec<String>,
    pub browser_mode: String,
    pub browser_profile: String,
    pub account_handle: String,
    pub auth_method: String,
    pub secrets: BTreeMap<String, String>,
    pub policies: BTreeMap<String, String>,
    pub rate_limits: BTreeMap<String, u64>,
    pub body: String,
}

impl SiteDoc {
    pub fn default_for(slug: &str, base_url: &str) -> Self {
        let host = url::Url::parse(base_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
            .unwrap_or_default();
        let allowed_hosts = if host.is_empty() { vec![] } else { vec![host] };
        let mut policies = BTreeMap::new();
        policies.insert("read".to_string(), "allow".to_string());
        policies.insert("draft".to_string(), "allow".to_string());
        policies.insert("login".to_string(), "ask".to_string());
        policies.insert("publish".to_string(), "ask".to_string());
        policies.insert("profile_edit".to_string(), "ask".to_string());
        policies.insert("bulk_engage".to_string(), "deny".to_string());

        let mut rate_limits = BTreeMap::new();
        rate_limits.insert("max_publishes_per_day".to_string(), 5);

        Self {
            site: slug.to_string(),
            display_name: slug.to_string(),
            base_url: base_url.to_string(),
            login_url: if base_url.is_empty() {
                String::new()
            } else {
                format!("{}/login", base_url.trim_end_matches('/'))
            },
            allowed_hosts,
            browser_mode: "embedded".to_string(),
            browser_profile: slug.to_string(),
            account_handle: String::new(),
            auth_method: "session_first".to_string(),
            secrets: BTreeMap::new(),
            policies,
            rate_limits,
            body: format!(
                "# {} — Site Playbook\n\n## Rules\n- Stop before publishing/submitting and request user approval.\n- On login wall, 2FA, or CAPTCHA emit waiting_for_human.\n",
                slug
            ),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct EncryptedEnvelope {
    v: u8,
    alg: String,
    nonce: String,
    ciphertext: String,
}

// ---------------------------------------------------------------------------
// Paths & Validation
// ---------------------------------------------------------------------------

/// Layer-1 Markdown Site-Vault root (`~/.penelope/vault`, overridable via `PENELOPE_VAULT_DIR`).
pub fn vault_root() -> PathBuf {
    if let Ok(p) = std::env::var("PENELOPE_VAULT_DIR") {
        if !p.trim().is_empty() {
            return PathBuf::from(p.trim());
        }
    }
    #[cfg(test)]
    return std::env::temp_dir().join(format!("penelope-site-vault-test-{}", std::process::id()));
    #[cfg(not(test))]
    crate::platform::penelope_home().join("vault")
}

/// Layer-2 encrypted secret-store directory (`~/.penelope/policy-vault`, blocked by `policy::is_path_blocked`).
pub fn secret_store_dir() -> PathBuf {
    if let Ok(p) = std::env::var("PENELOPE_POLICY_VAULT_DIR") {
        if !p.trim().is_empty() {
            return PathBuf::from(p.trim());
        }
    }
    #[cfg(test)]
    return std::env::temp_dir().join(format!("penelope-policy-vault-test-{}", std::process::id()));
    #[cfg(not(test))]
    crate::policy::vault_dir_in(&crate::platform::penelope_home())
}

pub fn sites_dir_in(root: &Path) -> PathBuf {
    root.join("sites")
}

pub fn site_path_in(root: &Path, slug: &str) -> PathBuf {
    sites_dir_in(root).join(format!("{}.md", slug))
}

pub fn index_path_in(root: &Path) -> PathBuf {
    root.join("index.md")
}

pub fn credentials_path_in(secret_dir: &Path) -> PathBuf {
    secret_dir.join("credentials.enc")
}

pub fn master_key_path_in(secret_dir: &Path) -> PathBuf {
    secret_dir.join("vault.key")
}

pub fn valid_slug(slug: &str) -> bool {
    let s = slug.trim();
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('_')
        && !s.starts_with('.')
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

pub fn valid_field(field: &str) -> bool {
    let f = field.trim();
    !f.is_empty()
        && f.len() <= 32
        && f.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Parses `"vault:<slug>.<field>"` into `(slug, field)`.
pub fn parse_secret_ref(secret_ref: &str) -> Result<(String, String), String> {
    let rest = secret_ref
        .trim()
        .strip_prefix("vault:")
        .ok_or_else(|| format!("invalid secret_ref '{}': must start with 'vault:'", secret_ref))?;
    let (slug, field) = rest
        .split_once('.')
        .ok_or_else(|| format!("invalid secret_ref '{}': expected 'vault:<slug>.<field>'", secret_ref))?;
    if !valid_slug(slug) {
        return Err(format!("invalid site slug '{}' in secret_ref", slug));
    }
    if !valid_field(field) {
        return Err(format!("invalid field '{}' in secret_ref", field));
    }
    Ok((slug.to_string(), field.to_string()))
}

// ---------------------------------------------------------------------------
// Layer 1: Markdown Frontmatter Parsing, Writing & Obsidian index.md
// ---------------------------------------------------------------------------

fn unquote_yaml(raw: &str) -> String {
    let s = raw.trim();
    // Strip trailing inline comments outside quotes
    let s = if s.starts_with('"') || s.starts_with('\'') {
        s
    } else {
        s.split(" #").next().unwrap_or(s).trim()
    };
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        let inner = &s[1..s.len() - 1];
        inner.replace("\\\"", "\"").replace("\\\\", "\\")
    } else {
        s.to_string()
    }
}

fn quote_yaml(val: &str) -> String {
    let escaped = val.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{}\"", escaped)
}

pub fn parse_site_markdown(slug_fallback: &str, raw: &str) -> Result<SiteDoc, String> {
    let normalized = raw.replace("\r\n", "\n");
    let (fm, body) = if let Some(rest) = normalized.strip_prefix("---\n") {
        if let Some(pos) = rest.find("\n---\n") {
            (&rest[..pos], rest[pos + 5..].trim_start_matches('\n').to_string())
        } else if let Some(pos) = rest.find("\n---") {
            (&rest[..pos], rest[pos + 4..].trim_start_matches('\n').to_string())
        } else {
            return Err("unterminated YAML frontmatter in site markdown".to_string());
        }
    } else {
        ("", normalized)
    };

    let mut doc = SiteDoc::default_for(slug_fallback, "");
    doc.policies.clear();
    doc.rate_limits.clear();
    doc.body = body;

    let mut section = "";
    for line in fm.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let is_indented = line.starts_with(' ') || line.starts_with('\t');
        if is_indented {
            if section == "allowed_hosts" {
                if let Some(item) = trimmed.strip_prefix('-') {
                    let host = unquote_yaml(item).to_lowercase();
                    if !host.is_empty() && !doc.allowed_hosts.contains(&host) {
                        doc.allowed_hosts.push(host);
                    }
                }
            } else if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim().to_string();
                let val = unquote_yaml(v);
                match section {
                    "secrets" => {
                        if !key.is_empty() && !val.is_empty() {
                            doc.secrets.insert(key, val);
                        }
                    }
                    "policies" => {
                        if !key.is_empty() && !val.is_empty() {
                            doc.policies.insert(key, val);
                        }
                    }
                    "rate_limits" => {
                        if let Ok(n) = val.parse::<u64>() {
                            doc.rate_limits.insert(key, n);
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }

        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if val.is_empty() {
                section = match key {
                    "allowed_hosts" => "allowed_hosts",
                    "secrets" => "secrets",
                    "policies" => "policies",
                    "rate_limits" => "rate_limits",
                    _ => "",
                };
            } else {
                section = "";
                let clean = unquote_yaml(val);
                match key {
                    "site" => doc.site = clean,
                    "display_name" => doc.display_name = clean,
                    "base_url" => doc.base_url = clean,
                    "login_url" => doc.login_url = clean,
                    "browser_mode" => doc.browser_mode = clean,
                    "browser_profile" => doc.browser_profile = clean,
                    "account_handle" => doc.account_handle = clean,
                    "auth_method" => doc.auth_method = clean,
                    _ => {}
                }
            }
        }
    }

    if doc.site.is_empty() {
        doc.site = slug_fallback.to_string();
    }
    if doc.display_name.is_empty() {
        doc.display_name = doc.site.clone();
    }
    if doc.browser_mode != "attach" {
        doc.browser_mode = "embedded".to_string();
    }
    if doc.browser_profile.is_empty() {
        doc.browser_profile = doc.site.clone();
    }
    if doc.auth_method.is_empty() {
        doc.auth_method = "session_first".to_string();
    }
    // Ensure safe policy defaults if omitted
    doc.policies.entry("read".into()).or_insert_with(|| "allow".into());
    doc.policies.entry("draft".into()).or_insert_with(|| "allow".into());
    doc.policies.entry("login".into()).or_insert_with(|| "ask".into());
    doc.policies.entry("publish".into()).or_insert_with(|| "ask".into());
    doc.policies.entry("bulk_engage".into()).or_insert_with(|| "deny".into());
    Ok(doc)
}

pub fn render_site_markdown(doc: &SiteDoc) -> Result<String, String> {
    if !valid_slug(&doc.site) {
        return Err(format!("invalid site slug '{}'", doc.site));
    }
    // Hard invariant: NEVER write plaintext secret values into Markdown!
    for (k, v) in &doc.secrets {
        let expected_prefix = format!("vault:{}.", doc.site);
        if !v.starts_with(&expected_prefix) {
            return Err(format!(
                "refused to write non-vault secret '{}' for field '{}' into Markdown; must start with '{}'",
                v, k, expected_prefix
            ));
        }
    }
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("site: {}\n", doc.site));
    out.push_str(&format!("display_name: {}\n", quote_yaml(&doc.display_name)));
    out.push_str(&format!("base_url: {}\n", quote_yaml(&doc.base_url)));
    if !doc.login_url.is_empty() {
        out.push_str(&format!("login_url: {}\n", quote_yaml(&doc.login_url)));
    }
    out.push_str("allowed_hosts:\n");
    for h in &doc.allowed_hosts {
        out.push_str(&format!("  - {}\n", quote_yaml(&h.to_lowercase())));
    }
    out.push_str(&format!("browser_mode: {}\n", quote_yaml(&doc.browser_mode)));
    out.push_str(&format!("browser_profile: {}\n", quote_yaml(&doc.browser_profile)));
    if !doc.account_handle.is_empty() {
        out.push_str(&format!("account_handle: {}\n", quote_yaml(&doc.account_handle)));
    }
    out.push_str(&format!("auth_method: {}\n", quote_yaml(&doc.auth_method)));
    if !doc.secrets.is_empty() {
        out.push_str("secrets:\n");
        for (k, v) in &doc.secrets {
            out.push_str(&format!("  {}: {}\n", k, quote_yaml(v)));
        }
    }
    out.push_str("policies:\n");
    for (k, v) in &doc.policies {
        out.push_str(&format!("  {}: {}\n", k, quote_yaml(v)));
    }
    if !doc.rate_limits.is_empty() {
        out.push_str("rate_limits:\n");
        for (k, v) in &doc.rate_limits {
            out.push_str(&format!("  {}: {}\n", k, v));
        }
    }
    out.push_str("---\n\n");
    out.push_str(doc.body.trim_start_matches('\n'));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/// Regenerates `<vault_root>/index.md` with Obsidian `[[sites/<slug>]]` links.
pub fn write_index_in(vault_root: &Path) -> Result<PathBuf, String> {
    let sites = list_sites_in(vault_root)?;
    fs::create_dir_all(vault_root).map_err(|e| format!("cannot create {}: {}", vault_root.display(), e))?;
    let mut out = String::from("---\ntitle: \"Penelope Site-Vault\"\n---\n\n# Penelope Site-Vault\n\n");
    if sites.is_empty() {
        out.push_str("_No sites configured yet. Add one with `penelope vault add <slug>`._\n");
    } else {
        for s in &sites {
            let hosts = if s.allowed_hosts.is_empty() {
                "-".to_string()
            } else {
                s.allowed_hosts.join(", ")
            };
            out.push_str(&format!(
                "- [[sites/{}]] — {} ({} · mode: `{}` · hosts: `{}`)\n",
                s.site, s.display_name, s.base_url, s.browser_mode, hosts
            ));
        }
    }
    let idx = index_path_in(vault_root);
    fs::write(&idx, out).map_err(|e| format!("cannot write {}: {}", idx.display(), e))?;
    Ok(idx)
}

pub fn write_site_in(vault_root: &Path, doc: &SiteDoc) -> Result<PathBuf, String> {
    let md = render_site_markdown(doc)?;
    let dir = sites_dir_in(vault_root);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    let path = site_path_in(vault_root, &doc.site);
    fs::write(&path, md).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    write_index_in(vault_root)?;
    Ok(path)
}

pub fn read_site_in(vault_root: &Path, slug: &str) -> Result<SiteDoc, String> {
    if !valid_slug(slug) {
        return Err(format!("invalid site slug '{}'", slug));
    }
    let path = site_path_in(vault_root, slug);
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("site '{}' not found at {}: {}", slug, path.display(), e))?;
    parse_site_markdown(slug, &raw)
}

pub fn list_sites_in(vault_root: &Path) -> Result<Vec<SiteDoc>, String> {
    let dir = sites_dir_in(vault_root);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut sites = Vec::new();
    let entries = fs::read_dir(&dir).map_err(|e| format!("cannot read {}: {}", dir.display(), e))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else { continue };
        if !valid_slug(stem) {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(doc) = parse_site_markdown(stem, &raw) {
                sites.push(doc);
            }
        }
    }
    sites.sort_by(|a, b| a.site.cmp(&b.site));
    Ok(sites)
}

/// Appends a sanitized playbook note to `<slug>.md` after checking `policy::check` and secret patterns.
pub fn append_note_in(ctx: &Ctx, vault_root: &Path, slug: &str, note: &str) -> Result<String, String> {
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return Err("NOT saved. vault_note needs a non-empty note.".to_string());
    }
    if trimmed.chars().count() > 600 {
        return Err("NOT saved. vault_note must be at most 600 characters.".to_string());
    }
    // Policy check + secret scan: never allow secrets or policy-blocked text into Markdown playbooks
    crate::policy::check(ctx, trimmed)?;
    let (masked, hits) = crate::privacy::mask(trimmed);
    if hits > 0 || masked != trimmed {
        return Err("NOT saved. vault_note refused: text appears to contain a secret or credential. Use `penelope vault add` instead.".to_string());
    }
    let low = trimmed.to_lowercase();
    if low.contains("password=") || low.contains("totp=") || low.contains("api_key=") {
        return Err("NOT saved. vault_note refused: do not write credentials into Markdown playbooks.".to_string());
    }
    let mut doc = read_site_in(vault_root, slug)?;
    let clean_line = trimmed.replace('\r', " ").replace('\n', " ");
    if !doc.body.contains("## Learned Notes") {
        if !doc.body.ends_with('\n') {
            doc.body.push('\n');
        }
        doc.body.push_str("\n## Learned Notes\n");
    }
    if !doc.body.ends_with('\n') {
        doc.body.push('\n');
    }
    doc.body.push_str(&format!("- {}\n", clean_line));
    write_site_in(vault_root, &doc)?;
    Ok(format!("noted on site '{}': {}", slug, clean_line))
}

// ---------------------------------------------------------------------------
// Layer 2: Authenticated ChaCha20-Poly1305 Encrypted Credential Store (0600)
// ---------------------------------------------------------------------------

fn write_file_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("cannot open {}: {}", tmp.display(), e))?;
        f.write_all(bytes).map_err(|e| format!("cannot write {}: {}", tmp.display(), e))?;
        f.flush().map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, bytes).map_err(|e| format!("cannot write {}: {}", tmp.display(), e))?;
    }
    fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {}", path.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn keyring_enabled() -> bool {
    if cfg!(test) {
        return false;
    }
    std::env::var("PENELOPE_VAULT_NO_KEYRING").map(|v| v != "1").unwrap_or(true)
}

/// The keyring of a test, on its own thread: `None` is a computer without one, so no test opens the real keyring.
#[cfg(test)]
#[derive(Default, Clone, Copy)]
struct TestKeyring {
    locked: bool,
    key: Option<[u8; 32]>,
}

#[cfg(test)]
thread_local! {
    static TEST_KEYRING: std::cell::Cell<Option<TestKeyring>> = const { std::cell::Cell::new(None) };
}

fn keyring_lookup() -> Option<[u8; 32]> {
    #[cfg(test)]
    if let Some(ring) = TEST_KEYRING.with(|r| r.get()) {
        return ring.key.filter(|_| !ring.locked);
    }
    if !keyring_enabled() {
        return None;
    }
    let out = Command::new("secret-tool")
        .args(["lookup", "service", KEYRING_SERVICE, "account", KEYRING_ACCOUNT])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8(out.stdout).ok()?;
    let bytes = B64.decode(raw.trim()).ok()?;
    let arr: [u8; 32] = bytes.try_into().ok()?;
    Some(arr)
}

fn keyring_store(key: &[u8; 32]) -> bool {
    #[cfg(test)]
    if let Some(mut ring) = TEST_KEYRING.with(|r| r.get()) {
        if !ring.locked {
            ring.key = Some(*key);
            TEST_KEYRING.with(|r| r.set(Some(ring)));
        }
        return !ring.locked;
    }
    if !keyring_enabled() {
        return false;
    }
    let Ok(mut child) = Command::new("secret-tool")
        .args([
            "store",
            "--label=Penelope Vault Master Key",
            "service",
            KEYRING_SERVICE,
            "account",
            KEYRING_ACCOUNT,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(B64.encode(key).as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

const KEYRING_LOCKED: &str = "the keyring is locked, unlock it and try again";

fn read_key_file(path: &Path) -> Result<Option<[u8; 32]>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("cannot read vault master key: {}", e))?;
    let bytes = B64
        .decode(raw.trim())
        .map_err(|e| format!("corrupt vault master key: {}", e))?;
    bytes.try_into().map(Some).map_err(|_| "vault master key must be 32 bytes".to_string())
}

/// The key of the first store: the key file, else the keyring, else a fresh one. Only for when no `credentials.enc`
/// exists: an existing store is opened with a key that is there already (`open_store`).
fn load_or_create_master_key(secret_dir: &Path) -> Result<[u8; 32], String> {
    // 1. Local 0600 keyfile inside policy-vault/ (deterministic across headless + desktop runs)
    let key_path = master_key_path_in(secret_dir);
    if let Some(key) = read_key_file(&key_path)? {
        return Ok(key);
    }
    // 2. Try OS keyring via secret-tool when available
    if let Some(key) = keyring_lookup() {
        return Ok(key);
    }
    // 3. Generate a fresh 32-byte key, try OS keyring, and persist 0600 fallback in policy-vault/
    let rng = SystemRandom::new();
    let mut key = [0u8; 32];
    rng.fill(&mut key).map_err(|_| "failed to generate random master key".to_string())?;
    if !keyring_store(&key) {
        write_file_0600(&key_path, B64.encode(key).as_bytes())?;
    } else {
        // Also keep a 0600 fallback copy only if keyring lookup cannot read it back
        if keyring_lookup().is_none() {
            write_file_0600(&key_path, B64.encode(key).as_bytes())?;
        }
    }
    Ok(key)
}

/// The stored secrets and the key that opened them, `None` without a store.
type OpenStore = Option<([u8; 32], BTreeMap<String, String>)>;

/// Opens `credentials.enc` with the key file or else the keyring, whichever decrypts it. It never makes a key: with a
/// locked keyring a new one would hide the right one for good.
fn open_store(secret_dir: &Path) -> Result<OpenStore, String> {
    let enc_path = credentials_path_in(secret_dir);
    if !enc_path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&enc_path)
        .map_err(|e| format!("cannot read credentials store: {}", e))?;
    let env: EncryptedEnvelope = serde_json::from_str(&raw)
        .map_err(|e| format!("corrupt credentials store: {}", e))?;
    if env.v != 1 || env.alg != "chacha20-poly1305" {
        return Err(format!("unsupported credentials store format v={} alg={}", env.v, env.alg));
    }
    let nonce_bytes = B64.decode(&env.nonce).map_err(|_| "invalid nonce encoding".to_string())?;
    let nonce_arr: [u8; 12] = nonce_bytes
        .try_into()
        .map_err(|_| "invalid nonce length".to_string())?;
    let sealed = B64
        .decode(&env.ciphertext)
        .map_err(|_| "invalid ciphertext encoding".to_string())?;
    let open = |key_bytes: [u8; 32]| -> Result<OpenStore, String> {
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key_bytes)
            .map_err(|_| "invalid master key".to_string())?;
        let mut in_out = sealed.clone();
        let plain = LessSafeKey::new(unbound)
            .open_in_place(Nonce::assume_unique_for_key(nonce_arr), Aad::from(AAD_LABEL), &mut in_out)
            .map_err(|_| "credentials store decryption failed (authentication error)".to_string())?;
        let map = serde_json::from_slice::<BTreeMap<String, String>>(plain)
            .map_err(|e| format!("corrupt decrypted credentials payload: {}", e))?;
        Ok(Some((key_bytes, map)))
    };
    if let Ok(Some(key)) = read_key_file(&master_key_path_in(secret_dir)) {
        if let Ok(store) = open(key) {
            return Ok(store);
        }
    }
    open(keyring_lookup().ok_or_else(|| KEYRING_LOCKED.to_string())?)
}

fn load_secret_map_in(secret_dir: &Path) -> Result<BTreeMap<String, String>, String> {
    Ok(open_store(secret_dir)?.map(|(_, map)| map).unwrap_or_default())
}

fn save_secret_map_in(secret_dir: &Path, map: &BTreeMap<String, String>) -> Result<(), String> {
    let key_bytes = match open_store(secret_dir)? {
        Some((key, _)) => key,
        None => load_or_create_master_key(secret_dir)?,
    };
    let rng = SystemRandom::new();
    let mut nonce_arr = [0u8; 12];
    rng.fill(&mut nonce_arr).map_err(|_| "failed to generate nonce".to_string())?;
    let mut in_out = serde_json::to_vec(map).map_err(|e| e.to_string())?;
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key_bytes)
        .map_err(|_| "invalid master key".to_string())?;
    let key = LessSafeKey::new(unbound);
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_arr),
        Aad::from(AAD_LABEL),
        &mut in_out,
    )
    .map_err(|_| "credentials encryption failed".to_string())?;
    let env = EncryptedEnvelope {
        v: 1,
        alg: "chacha20-poly1305".to_string(),
        nonce: B64.encode(nonce_arr),
        ciphertext: B64.encode(&in_out),
    };
    let json = serde_json::to_vec_pretty(&env).map_err(|e| e.to_string())?;
    write_file_0600(&credentials_path_in(secret_dir), &json)
}

pub fn set_secret_in(secret_dir: &Path, slug: &str, field: &str, value: &str) -> Result<String, String> {
    if !valid_slug(slug) {
        return Err(format!("invalid site slug '{}'", slug));
    }
    if !valid_field(field) {
        return Err(format!("invalid field name '{}'", field));
    }
    if value.is_empty() {
        return Err("secret value cannot be empty".to_string());
    }
    let mut map = load_secret_map_in(secret_dir)?;
    let key = format!("{}.{}", slug, field);
    map.insert(key.clone(), value.to_string());
    save_secret_map_in(secret_dir, &map)?;
    Ok(format!("vault:{}", key))
}

pub fn get_secret_in(secret_dir: &Path, slug: &str, field: &str) -> Result<Option<String>, String> {
    if !valid_slug(slug) || !valid_field(field) {
        return Ok(None);
    }
    let map = load_secret_map_in(secret_dir)?;
    Ok(map.get(&format!("{}.{}", slug, field)).cloned())
}

pub fn all_secret_values_in(secret_dir: &Path) -> Vec<String> {
    load_secret_map_in(secret_dir)
        .map(|m| m.into_values().filter(|v| !v.trim().is_empty()).collect())
        .unwrap_or_default()
}

pub fn all_secret_values() -> Vec<String> {
    all_secret_values_in(&secret_store_dir())
}

/// The text without any stored value: a page shows a user name in its field after `fill_secret`, and greets with it
/// after the sign-in. A value counts in any case of its letters, as ScreenCodec escapes it, and cut by ScreenCodec
/// (`\+N`), and as an address or a form writes it (`%40`). A user name, a value under 8 characters and a number count as a
/// whole word only, so a name like "admin" leaves "administrator" alone and a PIN leaves ids and longer numbers alone.
pub fn hide_in(stored: &BTreeMap<String, String>, text: &str) -> String {
    let escaped = |v: &str| v.chars().map(|c| match c {
        '"' | '\\' => format!("\\{}", c),
        ' '..='~' => c.to_string(),
        c => format!("\\u{{{:x}}}", c as u32),
    }).collect::<String>();
    // What JavaScript's encodeURIComponent, a form and a strict encoder keep as it is.
    let percent = |v: &str, keep: &str, space: &str| v.bytes().map(|b| match b {
        b' ' => space.to_string(),
        b if b.is_ascii_alphanumeric() || keep.as_bytes().contains(&b) => (b as char).to_string(),
        b => format!("%{:02X}", b),
    }).collect::<String>();
    let mut list: Vec<(String, bool)> = stored.iter()
        .map(|(k, v)| (v.trim(), k.ends_with(".username") || v.trim().chars().count() < 8 || v.trim().bytes().all(|b| b.is_ascii_digit())))
        .filter(|(v, _)| v.chars().count() >= 4)
        .flat_map(|(v, name)| [(v.to_string(), name), (escaped(v), name), (percent(v, "-_.!~*'()", "%20"), name), (percent(v, "*-._", "+"), name), (percent(v, "-._~", "%20"), name)])
        .collect();
    list.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.cmp(b)));
    list.dedup();
    let mut out = text.to_string();
    for (value, name) in &list {
        let needle = value.to_ascii_lowercase();
        let (mut done, mut rest) = (String::new(), out.as_str());
        loop {
            let low = rest.to_ascii_lowercase();
            let whole = low.find(&needle).map(|at| (at, needle.len()));
            // The start of the value right before the mark of a cut.
            let cut = low.match_indices("\\+").find_map(|(end, _)| {
                (6..needle.len()).rev().filter(|n| needle.is_char_boundary(*n)).find(|n| low[..end].ends_with(&needle[..*n])).map(|n| (end - n, n))
            });
            let Some((at, len)) = [whole, cut].into_iter().flatten().min() else { break };
            let word = |c: Option<char>| c.map(|c| c.is_alphanumeric()).unwrap_or(false);
            let inside = *name && (word(rest[..at].chars().next_back()) || word(rest[at + len..].chars().next()));
            done.push_str(&rest[..at]);
            done.push_str(if inside { &rest[at..at + len] } else { "•••" });
            rest = &rest[at + len..];
        }
        done.push_str(rest);
        out = done;
    }
    out
}

pub fn hide(text: &str) -> String {
    match load_secret_map_in(&secret_store_dir()) {
        Ok(stored) if !stored.is_empty() => hide_in(&stored, text),
        _ => text.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Origin-Binding Verifier (blocks phishing & cross-origin secret exfiltration)
// ---------------------------------------------------------------------------

/// Strict host match against `allowed_hosts` (exact match or `*.domain.tld`).
pub fn host_matches_allowed(host: &str, allowed_hosts: &[String]) -> bool {
    let h = host.trim().trim_end_matches('.').to_lowercase();
    if h.is_empty() {
        return false;
    }
    allowed_hosts.iter().any(|entry| {
        let pat = entry.trim().trim_end_matches('.').to_lowercase();
        if pat.is_empty() {
            return false;
        }
        if let Some(suffix) = pat.strip_prefix("*.") {
            h == suffix || h.ends_with(&format!(".{}", suffix))
        } else {
            h == pat
        }
    })
}

/// Resolves `vault:<slug>.<field>` ONLY if `current_origin`'s host matches `allowed_hosts` of `<slug>.md`.
pub fn resolve_secret_for_origin_in(
    vault_root: &Path,
    secret_dir: &Path,
    slug: &str,
    field: &str,
    current_origin: &str,
) -> Result<String, String> {
    if !valid_slug(slug) {
        return Err(format!("NOT filled. Invalid vault site slug '{}'.", slug));
    }
    if !valid_field(field) {
        return Err(format!("NOT filled. Invalid vault field '{}'.", field));
    }
    let doc = read_site_in(vault_root, slug)?;
    let parsed = url::Url::parse(current_origin.trim())
        .map_err(|_| format!("NOT filled. Invalid current origin '{}'.", current_origin))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "NOT filled. Origin-binding refused scheme '{}' for vault:{}.{}.",
            parsed.scheme(),
            slug,
            field
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("NOT filled. Current origin '{}' has no host.", current_origin))?
        .to_lowercase();
    if parsed.scheme() == "http" && !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
        return Err(format!("NOT filled. {} is open without encryption (http). A login goes to an https page only.", host));
    }
    if !host_matches_allowed(&host, &doc.allowed_hosts) {
        return Err(format!(
            "NOT filled. Origin-binding refused vault:{}.{}: current host '{}' is not in allowed_hosts ({:?}) of {}.md.",
            slug, field, host, doc.allowed_hosts, slug
        ));
    }
    if doc.policies.get("login").map(|s| s.as_str()) == Some("deny") {
        return Err(format!(
            "NOT filled. Site '{}' policy denies login/secret injection.",
            slug
        ));
    }
    get_secret_in(secret_dir, slug, field)?
        .ok_or_else(|| format!("NOT filled. Secret 'vault:{}.{}' is not stored in credentials.enc.", slug, field))
}

pub fn resolve_secret_for_origin(slug: &str, field: &str, current_origin: &str) -> Result<String, String> {
    resolve_secret_for_origin_in(&vault_root(), &secret_store_dir(), slug, field, current_origin)
}

// ---------------------------------------------------------------------------
// Pre-LLM Credential Intake Interceptor (`/vault save <slug> key=value ...`)
// ---------------------------------------------------------------------------

const SECRET_FIELD_NAMES: &[&str] = &[
    "username", "password", "totp", "token", "api_key", "secret", "passphrase", "pin", "cookie",
];

/// Intercepts a structured `/vault save <slug> ...` user message BEFORE it reaches any LLM:
/// stores secrets encrypted in `credentials.enc`, updates `<slug>.md` with only `vault:` refs,
/// and returns a sanitized summary containing zero plaintext secrets.
pub fn intercept_credential_turn_in(vault_root: &Path, secret_dir: &Path, text: &str) -> Option<Result<String, String>> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix("/vault save ")?;
    let mut parts = rest.split_whitespace();
    let slug = parts.next().unwrap_or("").trim();
    if !valid_slug(slug) {
        return Some(Err(format!("invalid vault site slug '{}'", slug)));
    }
    let mut base_url = String::new();
    let mut browser_mode = String::new();
    let mut browser_profile = String::new();
    let mut stored_refs = Vec::new();
    let mut secret_pairs: Vec<(String, String)> = Vec::new();

    for tok in parts {
        let Some((k, v)) = tok.split_once('=') else { continue };
        let key = k.trim().to_lowercase();
        let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "url" | "base_url" => base_url = val,
            "mode" | "browser_mode" => browser_mode = val,
            "profile" | "browser_profile" => browser_profile = val,
            other if SECRET_FIELD_NAMES.contains(&other) || valid_field(other) => {
                secret_pairs.push((other.to_string(), val));
            }
            _ => {}
        }
    }

    let mut doc = read_site_in(vault_root, slug)
        .unwrap_or_else(|_| SiteDoc::default_for(slug, &base_url));
    if !base_url.is_empty() {
        doc.base_url = base_url.clone();
        if let Ok(u) = url::Url::parse(&base_url) {
            if let Some(h) = u.host_str() {
                let hl = h.to_lowercase();
                if !doc.allowed_hosts.contains(&hl) {
                    doc.allowed_hosts.push(hl);
                }
            }
        }
    }
    if browser_mode == "embedded" || browser_mode == "attach" {
        doc.browser_mode = browser_mode;
    }
    if !browser_profile.is_empty() {
        doc.browser_profile = browser_profile;
    }

    for (field, val) in secret_pairs {
        match set_secret_in(secret_dir, slug, &field, &val) {
            Ok(vref) => {
                doc.secrets.insert(field, vref.clone());
                stored_refs.push(vref);
            }
            Err(e) => return Some(Err(e)),
        }
    }

    if let Err(e) = write_site_in(vault_root, &doc) {
        return Some(Err(e));
    }

    Some(Ok(format!(
        "[vault-intake] Stored encrypted credentials for site '{}' ({}). Site playbook updated without plaintext secrets.",
        slug,
        if stored_refs.is_empty() {
            "no secret fields".to_string()
        } else {
            stored_refs.join(", ")
        }
    )))
}

pub fn intercept_credential_turn(text: &str) -> Option<Result<String, String>> {
    intercept_credential_turn_in(&vault_root(), &secret_store_dir(), text)
}

// ---------------------------------------------------------------------------
// Blob-Safe Tools (`vault_list`, `vault_read`, `vault_note`)
// ---------------------------------------------------------------------------

fn allowed_sites_for_current_actor(ctx: &Ctx) -> Option<Vec<String>> {
    let actor = crate::cursor::current();
    if actor.kind != "agent" || actor.name.is_empty() {
        return None;
    }
    // Fail-closed for agents: an empty `vault_sites` list denies all sites unless a slug or `"*"` is granted.
    Some(crate::agents::vault_sites_of(ctx, &actor.name))
}

pub(crate) fn site_is_permitted(allowed: &[String], slug: &str) -> bool {
    allowed.iter().any(|s| s == "*" || s == slug)
}

fn check_site_scope(ctx: &Ctx, slug: &str) -> Result<(), String> {
    if let Some(allowed) = allowed_sites_for_current_actor(ctx) {
        if !site_is_permitted(&allowed, slug) {
            return Err(format!(
                "NOT allowed. Agent is not permitted to access vault site '{}' (allowed: {}).",
                slug,
                if allowed.is_empty() { "none".to_string() } else { allowed.join(", ") }
            ));
        }
    }
    Ok(())
}

pub fn tool_list(ctx: &Ctx, _args: &Value) -> Result<String, String> {
    let root = vault_root();
    let scope = allowed_sites_for_current_actor(ctx);
    let sites: Vec<SiteDoc> = list_sites_in(&root)?
        .into_iter()
        .filter(|s| scope.as_ref().map(|a| site_is_permitted(a, &s.site)).unwrap_or(true))
        .collect();
    if sites.is_empty() {
        return Ok("No sites in vault. Add one with `penelope vault add <slug>`.".to_string());
    }
    let rows: Vec<Value> = sites
        .iter()
        .map(|s| {
            json!({
                "site": s.site,
                "display_name": s.display_name,
                "base_url": s.base_url,
                "allowed_hosts": s.allowed_hosts,
                "browser_mode": s.browser_mode,
                "browser_profile": s.browser_profile,
                "secret_refs": s.secrets.values().cloned().collect::<Vec<_>>(),
                "policies": s.policies,
            })
        })
        .collect();
    Ok(serde_json::to_string_pretty(&rows).unwrap_or_default())
}

pub fn tool_read(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let slug = args["site"].as_str().unwrap_or("").trim();
    if !valid_slug(slug) {
        return Err(format!("NOT read. Invalid site slug '{}'.", slug));
    }
    check_site_scope(ctx, slug)?;
    let root = vault_root();
    let doc = read_site_in(&root, slug)?;
    render_site_markdown(&doc)
}

pub fn tool_note(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let slug = args["site"].as_str().unwrap_or("").trim();
    let note = args["note"].as_str().unwrap_or("");
    if !valid_slug(slug) {
        return Err(format!("NOT saved. Invalid site slug '{}'.", slug));
    }
    check_site_scope(ctx, slug)?;
    append_note_in(ctx, &vault_root(), slug, note)
}

// ---------------------------------------------------------------------------
// Desktop CRUD API (Metadata Only — NEVER Returns Plaintext Secrets)
// ---------------------------------------------------------------------------

fn site_entry_json(s: &SiteDoc) -> Value {
    json!({
        "slug": s.site,
        "title": s.display_name,
        "base_url": s.base_url,
        "allowed_hosts": s.allowed_hosts,
        "fields": s.secrets.keys().cloned().collect::<Vec<String>>(),
        "notes": s.body,
        "browser_mode": s.browser_mode,
        "browser_profile": s.browser_profile,
    })
}

pub fn list_site_entries_in(vault_root: &Path) -> Vec<Value> {
    list_sites_in(vault_root)
        .unwrap_or_default()
        .iter()
        .map(site_entry_json)
        .collect()
}

pub fn upsert_site_entry_in(
    vault_root: &Path,
    secret_dir: &Path,
    slug: &str,
    title: &str,
    allowed_hosts: &[String],
    secrets: &[(String, String)],
    notes: &str,
) -> Result<Value, String> {
    let slug = slug.trim().to_lowercase();
    if !valid_slug(&slug) {
        return Err(format!("Invalid vault site slug '{}'.", slug));
    }
    let clean_hosts: Vec<String> = allowed_hosts
        .iter()
        .filter_map(|raw| {
            let t = raw.trim().to_lowercase();
            if t.is_empty() {
                return None;
            }
            if t.contains("://") {
                url::Url::parse(&t).ok().and_then(|u| u.host_str().map(|h| h.to_lowercase()))
            } else {
                Some(t.trim_end_matches('/').to_string())
            }
        })
        .fold(Vec::new(), |mut acc, h| {
            if !h.is_empty() && !acc.contains(&h) {
                acc.push(h);
            }
            acc
        });
    let existing = read_site_in(vault_root, &slug).ok();
    let existed = existing.is_some();
    let default_base = clean_hosts
        .first()
        .map(|h| format!("https://{}", h))
        .unwrap_or_default();
    let mut doc = existing.unwrap_or_else(|| SiteDoc::default_for(&slug, &default_base));
    if !title.trim().is_empty() {
        doc.display_name = title.trim().to_string();
    }
    if !clean_hosts.is_empty() {
        doc.allowed_hosts = clean_hosts.clone();
        if doc.base_url.is_empty() {
            doc.base_url = format!("https://{}", clean_hosts[0]);
            doc.login_url = format!("{}/login", doc.base_url.trim_end_matches('/'));
        }
    }
    if existed || !notes.trim().is_empty() {
        doc.body = notes.to_string();
    }
    for (raw_field, val) in secrets {
        let field = raw_field.trim().to_lowercase();
        if !valid_field(&field) {
            return Err(format!("Invalid secret field name '{}'.", raw_field));
        }
        if !val.is_empty() {
            let vref = set_secret_in(secret_dir, &slug, &field, val)?;
            doc.secrets.insert(field, vref);
        }
    }
    write_site_in(vault_root, &doc)?;
    Ok(site_entry_json(&doc))
}

pub fn delete_site_entry_in(vault_root: &Path, secret_dir: &Path, slug: &str) -> Result<bool, String> {
    let slug = slug.trim().to_lowercase();
    if !valid_slug(&slug) {
        return Err(format!("Invalid vault site slug '{}'.", slug));
    }
    // Before anything is removed: a store that cannot be opened keeps the site and its secrets.
    let mut map = load_secret_map_in(secret_dir)?;
    let path = site_path_in(vault_root, &slug);
    let existed = path.exists();
    if existed {
        fs::remove_file(&path).map_err(|e| format!("Failed to delete {}: {}", path.display(), e))?;
    }
    let prefix = format!("{}.", slug);
    let before = map.len();
    map.retain(|k, _| !k.starts_with(&prefix));
    if map.len() != before {
        save_secret_map_in(secret_dir, &map)?;
    }
    if vault_root.exists() {
        let _ = write_index_in(vault_root);
    }
    Ok(existed)
}

/// Lists all Site-Vault entries as metadata JSON (`slug`, `title`, `allowed_hosts`, `fields`, `notes`).
/// NEVER returns plaintext secrets.
pub fn list_site_entries(_ctx: &Ctx) -> Vec<serde_json::Value> {
    list_site_entries_in(&vault_root())
}

/// Creates or updates a Site-Vault entry and encrypts any provided `(field, plaintext)` secrets.
/// Returns metadata only (NEVER plaintext secrets).
pub fn upsert_site_entry(
    _ctx: &Ctx,
    slug: &str,
    title: &str,
    allowed_hosts: &[String],
    secrets: &[(String, String)],
    notes: &str,
) -> Result<serde_json::Value, String> {
    upsert_site_entry_in(&vault_root(), &secret_store_dir(), slug, title, allowed_hosts, secrets, notes)
}

/// Deletes a Site-Vault entry and scrubs its encrypted credentials. Returns `true` if it existed.
pub fn delete_site_entry(_ctx: &Ctx, slug: &str) -> Result<bool, String> {
    delete_site_entry_in(&vault_root(), &secret_store_dir(), slug)
}

/// CLI helper: adds/updates a site + stores one encrypted secret field.
pub fn cli_add_in(
    vault_root: &Path,
    secret_dir: &Path,
    slug: &str,
    base_url: Option<&str>,
    field: &str,
    secret_value: &str,
    browser_mode: Option<&str>,
    browser_profile: Option<&str>,
    username: Option<&str>,
) -> Result<(PathBuf, String), String> {
    if !valid_slug(slug) {
        return Err(format!("invalid site slug '{}': use lowercase letters, digits, '-' or '_'", slug));
    }
    if !valid_field(field) {
        return Err(format!("invalid secret field '{}'", field));
    }
    let mut doc = read_site_in(vault_root, slug)
        .unwrap_or_else(|_| SiteDoc::default_for(slug, base_url.unwrap_or("")));
    if let Some(u) = base_url.filter(|s| !s.trim().is_empty()) {
        doc.base_url = u.trim().to_string();
        if let Ok(parsed) = url::Url::parse(u.trim()) {
            if let Some(h) = parsed.host_str() {
                let hl = h.to_lowercase();
                if !doc.allowed_hosts.contains(&hl) {
                    doc.allowed_hosts.push(hl);
                }
            }
        }
    }
    if let Some(m) = browser_mode.filter(|m| *m == "embedded" || *m == "attach") {
        doc.browser_mode = m.to_string();
    }
    if let Some(p) = browser_profile.filter(|s| !s.trim().is_empty()) {
        doc.browser_profile = p.trim().to_string();
    }
    if let Some(user) = username.filter(|s| !s.trim().is_empty()) {
        let uref = set_secret_in(secret_dir, slug, "username", user.trim())?;
        doc.secrets.insert("username".to_string(), uref);
    }
    let sref = set_secret_in(secret_dir, slug, field, secret_value)?;
    doc.secrets.insert(field.to_string(), sref.clone());
    let md_path = write_site_in(vault_root, &doc)?;
    Ok((md_path, sref))
}

// ---------------------------------------------------------------------------------------------------------------------
// The sites for the desktop window: rows without any secret value, save and delete
// ---------------------------------------------------------------------------------------------------------------------

fn site_row(doc: &SiteDoc) -> Value {
    json!({
        "site": doc.site,
        "display_name": doc.display_name,
        "base_url": doc.base_url,
        "account_handle": doc.account_handle,
        "browser_mode": doc.browser_mode,
        "allowed_hosts": doc.allowed_hosts,
        "fields": doc.secrets.keys().collect::<Vec<_>>(),
        "policies": doc.policies,
    })
}

pub fn site_rows_in(vault_root: &Path) -> Vec<Value> {
    list_sites_in(vault_root).unwrap_or_default().iter().map(site_row).collect()
}

/// One row per site: site, display_name, base_url, account_handle, browser_mode, allowed_hosts, the names of the stored
/// secrets (`fields`) and policies. Never a secret value.
pub fn site_rows() -> Vec<Value> {
    site_rows_in(&vault_root())
}

fn check_base_url(base_url: &str) -> Result<url::Url, String> {
    let refused = || "NOT saved. The address has to be https://... (http only for localhost or 127.0.0.1), without a user name or password in it.".to_string();
    let u = url::Url::parse(base_url).map_err(|_| refused())?;
    let host = u.host_str().filter(|h| !h.is_empty()).ok_or_else(refused)?;
    let scheme_ok = u.scheme() == "https" || (u.scheme() == "http" && matches!(host, "localhost" | "127.0.0.1"));
    if !scheme_ok || !u.username().is_empty() || u.password().is_some() {
        return Err(refused());
    }
    Ok(u)
}

/// Adds or edits a site. An empty value leaves what is stored; an empty `secret` stores no secret.
pub fn save_site_in(
    vault_root: &Path,
    secret_dir: &Path,
    slug: &str,
    base_url: &str,
    username: &str,
    field: &str,
    secret: &str,
    browser_mode: &str,
) -> Result<Value, String> {
    let (slug, base_url, username, field) = (slug.trim(), base_url.trim(), username.trim(), field.trim());
    if !valid_slug(slug) {
        return Err(format!("NOT saved. Invalid site slug '{}'.", slug));
    }
    if (!field.is_empty() || !secret.is_empty()) && !valid_field(field) {
        return Err(format!("NOT saved. Invalid secret field '{}'.", field));
    }
    if !matches!(browser_mode, "" | "embedded" | "attach") {
        return Err("NOT saved. browser_mode is embedded or attach.".to_string());
    }
    if username.chars().any(char::is_control) {
        return Err("NOT saved. The user name has control characters.".to_string());
    }
    let url = if base_url.is_empty() { None } else { Some(check_base_url(base_url)?) };
    let mut doc = if site_path_in(vault_root, slug).exists() {
        read_site_in(vault_root, slug)?
    } else if url.is_some() {
        SiteDoc::default_for(slug, base_url)
    } else {
        return Err("NOT saved. A new site needs its address.".to_string());
    };
    if let Some(u) = url {
        doc.base_url = base_url.to_string();
        let host = u.host_str().unwrap_or("").to_lowercase();
        if !doc.allowed_hosts.contains(&host) {
            doc.allowed_hosts.push(host);
        }
    }
    if !browser_mode.is_empty() {
        doc.browser_mode = browser_mode.to_string();
    }
    if !username.is_empty() {
        doc.account_handle = username.to_string();
    }
    write_site_in(vault_root, &doc)?;
    if !secret.is_empty() {
        let user = Some(username).filter(|u| !u.is_empty());
        cli_add_in(vault_root, secret_dir, slug, None, field, secret, None, None, user)?;
    }
    Ok(site_row(&read_site_in(vault_root, slug)?))
}

pub fn save_site(slug: &str, base_url: &str, username: &str, field: &str, secret: &str, browser_mode: &str) -> Result<Value, String> {
    save_site_in(&vault_root(), &secret_store_dir(), slug, base_url, username, field, secret, browser_mode)
}

/// The address of a sign-in page without its query: it may hold a token.
pub fn login_address(url: &str) -> Result<String, String> {
    let mut u = check_base_url(url.trim()).map_err(|e| e.replacen("NOT saved. ", "", 1))?;
    u.set_query(None);
    u.set_fragment(None);
    Ok(u.to_string())
}

/// The site of the vault that belongs to this host, and its slug: a stored one, else one made from the host.
fn login_slug_in(vault_root: &Path, url: &str) -> Result<String, String> {
    let host = check_base_url(url)?.host_str().unwrap_or("").to_lowercase();
    let known = list_sites_in(vault_root)?.into_iter().find(|s| host_matches_allowed(&host, &s.allowed_hosts));
    if let Some(site) = known { return Ok(site.site); }
    let name: String = host.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(60).collect();
    // `my.bank.com` and `my-bank.com` make the same name: a name that belongs to another host gets a number.
    (1..100).map(|n| if n == 1 { name.clone() } else { format!("{}-{}", name, n) })
        .find(|slug| valid_slug(slug) && !site_path_in(vault_root, slug).exists())
        .ok_or_else(|| format!("NOT saved. No site name for {}.", host))
}

/// Stores what the person typed into a login question. Both values are secrets: the user name is not written into the
/// page of the site either, because a model may read that page.
pub fn save_login_in(vault_root: &Path, secret_dir: &Path, url: &str, username: &str, password: &str) -> Result<String, String> {
    let (url, username) = (login_address(url)?, username.trim());
    if username.is_empty() || password.is_empty() || username.chars().any(char::is_control) {
        return Err("NOT saved. A login needs a user name and a password.".to_string());
    }
    let slug = login_slug_in(vault_root, &url)?;
    let base = if site_path_in(vault_root, &slug).exists() { None } else { Some(url.as_str()) };
    cli_add_in(vault_root, secret_dir, &slug, base, "password", password, None, None, Some(username))?;
    Ok(slug)
}

pub fn save_login(url: &str, username: &str, password: &str) -> Result<String, String> {
    save_login_in(&vault_root(), &secret_store_dir(), url, username, password)
}

/// The slug and the references of the login stored for the host of `url`. None without both a user name and a password.
pub fn login_refs_in(vault_root: &Path, secret_dir: &Path, url: &str) -> Option<(String, Vec<String>)> {
    let slug = login_slug_in(vault_root, url).ok()?;
    let both = ["username", "password"].iter().all(|f| matches!(get_secret_in(secret_dir, &slug, f), Ok(Some(v)) if !v.is_empty()));
    both.then(|| (slug.clone(), vec![format!("vault:{}.username", slug), format!("vault:{}.password", slug)]))
}

pub fn login_refs(url: &str) -> Option<(String, Vec<String>)> {
    login_refs_in(&vault_root(), &secret_store_dir(), url)
}

pub fn delete_secret_in(vault_root: &Path, secret_dir: &Path, slug: &str, field: &str) -> Result<(), String> {
    if !valid_slug(slug) || !valid_field(field) {
        return Err("NOT deleted. Invalid site slug or field.".to_string());
    }
    let (slug, field) = (slug.trim(), field.trim());
    let mut map = load_secret_map_in(secret_dir)?;
    let stored = map.remove(&format!("{}.{}", slug, field)).is_some();
    if stored {
        save_secret_map_in(secret_dir, &map)?;
    }
    let mut doc = read_site_in(vault_root, slug)?;
    if doc.secrets.remove(field).is_some() {
        write_site_in(vault_root, &doc)?;
    } else if !stored {
        return Err(format!("NOT deleted. Site '{}' has no secret '{}'.", slug, field));
    }
    Ok(())
}

pub fn delete_secret(slug: &str, field: &str) -> Result<(), String> {
    delete_secret_in(&vault_root(), &secret_store_dir(), slug, field)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_of_the_card_lies_encrypted_and_its_page_names_no_user() {
        let base = std::env::temp_dir().join(format!("penelope-login-card-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (v, s) = (base.join("vault"), base.join("secrets"));
        let url = "https://62-83-75-122.sslip.io/accounts/login/?next=/";
        assert!(login_refs_in(&v, &s, url).is_none());
        let slug = save_login_in(&v, &s, url, "person@example.org", "a b=\"c'9").unwrap();
        assert_eq!(slug, "62-83-75-122-sslip-io");
        let (_, refs) = login_refs_in(&v, &s, "https://62-83-75-122.sslip.io/").unwrap();
        assert_eq!(refs, ["vault:62-83-75-122-sslip-io.username", "vault:62-83-75-122-sslip-io.password"]);
        assert_eq!(get_secret_in(&s, &slug, "password").unwrap().as_deref(), Some("a b=\"c'9"));
        for f in walk(&base) {
            let text = String::from_utf8_lossy(&fs::read(&f).unwrap()).to_string();
            assert!(!text.contains("person@example.org") && !text.contains("c'9"), "plain text in {}", f.display());
        }
        // A second login of the same host replaces the first, another host gets its own site.
        assert_eq!(save_login_in(&v, &s, url, "other@example.org", "x").unwrap(), slug);
        assert_ne!(save_login_in(&v, &s, "https://example.org/", "a", "b").unwrap(), slug);
        assert!(save_login_in(&v, &s, "http://example.org/", "a", "b").is_err());
        assert!(save_login_in(&v, &s, url, "a", "").is_err());
        // Two hosts that make the same name stay two sites, and neither sees the login of the other.
        let first = save_login_in(&v, &s, "https://my.bank.com/", "one@example.org", "first-pass").unwrap();
        assert!(login_refs_in(&v, &s, "https://my-bank.com/").is_none());
        let second = save_login_in(&v, &s, "https://my-bank.com/", "two@example.org", "second-pass").unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("my-bank-com", "my-bank-com-2"));
        assert_eq!(resolve_secret_for_origin_in(&v, &s, &first, "password", "https://my.bank.com/in").unwrap(), "first-pass");
        assert!(resolve_secret_for_origin_in(&v, &s, &first, "password", "http://my.bank.com/in").unwrap_err().contains("http"));
        assert!(resolve_secret_for_origin_in(&v, &s, &first, "password", "https://my-bank.com/in").is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_page_text_loses_every_stored_value_and_nothing_else() {
        let stored: BTreeMap<String, String> = [("a.username", "admin"), ("a.password", "Gr\u{fc}n\"9\\x"), ("b.username", "person@example.org"), ("b.pin", "123")]
            .map(|(k, v)| (k.to_string(), v.to_string())).into();
        let hide = |t: &str| hide_in(&stored, t);
        assert_eq!(hide("Hi Person@Example.org, person@example.org"), "Hi •••, •••");
        assert_eq!(hide("admin, administrator, superadmin"), "•••, administrator, superadmin");
        assert_eq!(hide("k.dom f1: \"Gr\\u{fc}n\\\"9\\\\x\" and Gr\u{fc}n\"9\\x"), "k.dom f1: \"•••\" and •••");
        assert_eq!(hide("k.dom f1: \"mail person@exam\\+9\""), "k.dom f1: \"mail •••\\+9\"");
        assert_eq!(hide("code 123 \u{201e}\u{fc}\u{201c}"), "code 123 \u{201e}\u{fc}\u{201c}");
        assert_eq!(hide("https://a.example/?user=person%40example.org&pw=Gr%C3%BCn%229%5Cx"), "https://a.example/?user=•••&pw=•••", "as a form sends it");
        let short: BTreeMap<String, String> = [("a.password", "test"), ("b.password", "123456")].map(|(k, v)| (k.to_string(), v.to_string())).into();
        assert_eq!(hide_in(&short, "test, testing, id1234567, 123456, a \"test\""), "•••, testing, id1234567, •••, a \"•••\"", "a short value or a number counts as a whole word");
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir).into_iter().flatten().flatten().flat_map(|e| if e.path().is_dir() { walk(&e.path()) } else { vec![e.path()] }).collect()
    }

    #[test]
    fn the_window_rows_hold_no_secret_and_a_bad_address_or_slug_is_refused() {
        let (v, s) = temp_dirs("rows");
        let secret = "sehr-geheim-4711";
        let row = save_site_in(&v, &s, "x-me", "https://x.com", "@me", "password", secret, "embedded").unwrap();
        assert_eq!((row["account_handle"].as_str(), row["base_url"].as_str()), (Some("@me"), Some("https://x.com")));
        let rows = serde_json::to_string(&site_rows_in(&v)).unwrap();
        assert!(rows.contains("password") && !rows.contains(secret), "{}", rows);
        // an edit without a secret keeps the stored one
        save_site_in(&v, &s, "x-me", "", "", "", "", "attach").unwrap();
        assert_eq!(get_secret_in(&s, "x-me", "password").unwrap().as_deref(), Some(secret));
        for bad in ["http://evil", "ftp://x.com", "https://u:p@x.com", "http://localhost.evil.com"] {
            assert!(save_site_in(&v, &s, "other", bad, "", "", "", "").is_err(), "{}", bad);
        }
        assert!(save_site_in(&v, &s, "local", "http://127.0.0.1:8080", "", "", "", "").is_ok());
        assert!(save_site_in(&v, &s, "../evil", "https://x.com", "", "", "", "").is_err());
        assert!(save_site_in(&v, &s, "x-me", "", "", "../f", "a", "").is_err());
        delete_secret_in(&v, &s, "x-me", "password").unwrap();
        assert_eq!(get_secret_in(&s, "x-me", "password").unwrap(), None);
        assert!(delete_secret_in(&v, &s, "x-me", "password").is_err());
    }

    fn temp_dirs(tag: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "penelope-vault-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let v = base.join("vault");
        let s = base.join("policy-vault");
        let _ = fs::create_dir_all(&v);
        let _ = fs::create_dir_all(&s);
        (v, s)
    }

    #[test]
    fn encrypt_decrypt_roundtrip_and_zero_plaintext_in_markdown() {
        let (vroot, sdir) = temp_dirs("roundtrip");
        let secret = "S3cr3t!Pass#2026_NoLeak";
        let (md_path, sref) = cli_add_in(
            &vroot,
            &sdir,
            "demo",
            Some("https://demo.example.com"),
            "password",
            secret,
            Some("embedded"),
            Some("demo"),
            Some("alice@demo.example.com"),
        )
        .expect("cli_add_in should succeed");

        assert_eq!(sref, "vault:demo.password");

        // Layer 1 Markdown must contain ZERO plaintext secrets
        let md_text = fs::read_to_string(&md_path).unwrap();
        assert!(md_text.contains("vault:demo.password"));
        assert!(md_text.contains("vault:demo.username"));
        assert!(!md_text.contains(secret), "plaintext secret leaked into .md!");
        assert!(!md_text.contains("alice@demo.example.com"), "plaintext username leaked into .md!");

        // Obsidian index.md must link to [[sites/demo]]
        let idx = fs::read_to_string(index_path_in(&vroot)).unwrap();
        assert!(idx.contains("[[sites/demo]]"));

        // Layer 2 credentials.enc must be encrypted (not plaintext) and mode 0600 on Unix
        let enc_path = credentials_path_in(&sdir);
        let enc_raw = fs::read_to_string(&enc_path).unwrap();
        assert!(!enc_raw.contains(secret), "plaintext secret found in credentials.enc!");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&enc_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "credentials.enc must be mode 0600");
        }

        // Roundtrip decryption returns exact secret
        assert_eq!(get_secret_in(&sdir, "demo", "password").unwrap().as_deref(), Some(secret));
        assert_eq!(
            get_secret_in(&sdir, "demo", "username").unwrap().as_deref(),
            Some("alice@demo.example.com")
        );

        let _ = fs::remove_dir_all(vroot.parent().unwrap());
    }

    #[test]
    fn a_locked_keyring_is_an_error_and_no_new_key_is_made() {
        let (v, s) = temp_dirs("locked");
        let ring = |locked: bool| TEST_KEYRING.with(|r| r.set(Some(TestKeyring { locked, key: r.get().and_then(|k| k.key) })));
        ring(false);
        save_site_in(&v, &s, "x-me", "https://x.com", "@me", "password", "pw-4711", "embedded").unwrap();
        assert!(!master_key_path_in(&s).exists(), "the key lives in the keyring");
        let stored = fs::read(credentials_path_in(&s)).unwrap();

        ring(true);
        let locked = "the keyring is locked, unlock it and try again";
        assert_eq!(get_secret_in(&s, "x-me", "password").unwrap_err(), locked);
        assert_eq!(set_secret_in(&s, "x-me", "password", "new").unwrap_err(), locked);
        assert_eq!(delete_secret_in(&v, &s, "x-me", "password").unwrap_err(), locked);
        assert_eq!(delete_site_entry_in(&v, &s, "x-me").unwrap_err(), locked);
        assert!(site_path_in(&v, "x-me").exists());
        assert!(!master_key_path_in(&s).exists(), "no new key file");
        assert_eq!(fs::read(credentials_path_in(&s)).unwrap(), stored);

        ring(false);
        assert_eq!(get_secret_in(&s, "x-me", "password").unwrap().as_deref(), Some("pw-4711"));
        // a wrong key file next to the right keyring entry: the key that opens the store is used, and both stay
        let wrong = B64.encode([7u8; 32]);
        fs::write(master_key_path_in(&s), &wrong).unwrap();
        assert_eq!(get_secret_in(&s, "x-me", "password").unwrap().as_deref(), Some("pw-4711"));
        set_secret_in(&s, "x-me", "password", "pw-2").unwrap();
        assert_eq!(get_secret_in(&s, "x-me", "password").unwrap().as_deref(), Some("pw-2"));
        assert_eq!(fs::read_to_string(master_key_path_in(&s)).unwrap(), wrong);
        TEST_KEYRING.with(|r| r.set(None));
    }

    #[test]
    fn policy_blocks_credentials_enc_and_policy_vault() {
        let root = std::env::temp_dir().join(format!("penelope-vault-policy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ctx = crate::config::load(&root);
        assert!(crate::policy::is_path_blocked(
            &ctx,
            Path::new("/home/user/.penelope/policy-vault/credentials.enc")
        ));
        assert!(crate::policy::is_path_blocked(
            &ctx,
            Path::new("/tmp/anywhere/credentials.enc")
        ));
        assert!(crate::policy::is_path_blocked(
            &ctx,
            Path::new("/home/user/.penelope/policy-vault/vault.key")
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn origin_binding_blocks_evil_origins_and_allows_listed_hosts() {
        let (vroot, sdir) = temp_dirs("origin");
        let secret = "MyXAccountPass!99";
        cli_add_in(
            &vroot,
            &sdir,
            "x-demo",
            Some("https://x.com"),
            "password",
            secret,
            None,
            None,
            None,
        )
        .unwrap();

        // Exact allowed origin succeeds
        let got = resolve_secret_for_origin_in(&vroot, &sdir, "x-demo", "password", "https://x.com/i/flow/login")
            .expect("allowed host should resolve");
        assert_eq!(got, secret);

        // Phishing / mismatched hosts are hard-blocked
        for evil in [
            "https://evil.example/login",
            "https://x.com.evil.example/login",
            "https://notx.com/login",
            "file:///tmp/phish.html",
            "javascript:alert(1)",
        ] {
            let err = resolve_secret_for_origin_in(&vroot, &sdir, "x-demo", "password", evil)
                .expect_err("evil origin must be rejected");
            assert!(err.contains("Origin-binding") || err.contains("Invalid"), "unexpected err for {}: {}", evil, err);
        }

        let _ = fs::remove_dir_all(vroot.parent().unwrap());
    }

    #[test]
    fn intercept_credential_turn_strips_plaintext_before_llm() {
        let (vroot, sdir) = temp_dirs("intake");
        let msg = "/vault save github-demo url=https://github.com username=rene password=SuperSecretGH_42";
        let out = intercept_credential_turn_in(&vroot, &sdir, msg)
            .expect("should match /vault save")
            .expect("should succeed");
        assert!(out.contains("vault:github-demo.password"));
        assert!(!out.contains("SuperSecretGH_42"));
        assert_eq!(
            get_secret_in(&sdir, "github-demo", "password").unwrap().as_deref(),
            Some("SuperSecretGH_42")
        );
        let md = fs::read_to_string(site_path_in(&vroot, "github-demo")).unwrap();
        assert!(!md.contains("SuperSecretGH_42"));
        let _ = fs::remove_dir_all(vroot.parent().unwrap());
    }

    #[test]
    fn agent_vault_sites_is_fail_closed_and_wildcard_or_explicit_slug_unlocks() {
        let dir = std::env::temp_dir().join(format!("penelope-vault-fc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));

        // Store three agents: empty vault_sites, explicit slug, and wildcard "*"
        let mut empty_spec = crate::agents::Spec { name: "zero".into(), role: "worker".into(), ..Default::default() };
        empty_spec.vault_sites = vec![];
        crate::agents::save(&ctx, &empty_spec).unwrap();

        let mut scoped_spec = crate::agents::Spec { name: "scoped".into(), role: "worker".into(), ..Default::default() };
        scoped_spec.vault_sites = vec!["github".into()];
        crate::agents::save(&ctx, &scoped_spec).unwrap();

        let mut wild_spec = crate::agents::Spec { name: "wild".into(), role: "worker".into(), ..Default::default() };
        wild_spec.vault_sites = vec!["*".into()];
        crate::agents::save(&ctx, &wild_spec).unwrap();

        // Non-agent (main lead / human) stays unrestricted
        assert!(check_site_scope(&ctx, "github").is_ok());

        // Agent with empty vault_sites is FAIL-CLOSED
        {
            let _a = crate::cursor::enter(crate::cursor::Actor::agent("zero", None));
            let err = check_site_scope(&ctx, "github").unwrap_err();
            assert!(err.contains("NOT allowed"), "{}", err);
        }

        // Agent with explicit slug may access only that slug
        {
            let _a = crate::cursor::enter(crate::cursor::Actor::agent("scoped", None));
            assert!(check_site_scope(&ctx, "github").is_ok());
            assert!(check_site_scope(&ctx, "stripe").is_err());
        }

        // Agent with wildcard "*" may access any slug
        {
            let _a = crate::cursor::enter(crate::cursor::Actor::agent("wild", None));
            assert!(check_site_scope(&ctx, "github").is_ok());
            assert!(check_site_scope(&ctx, "stripe").is_ok());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_crud_api_lists_upserts_deletes_and_never_leaks_plaintext_secrets() {
        let (vroot, sdir) = temp_dirs("desktop-crud");
        let secret_pw = "UltraSecretVaultPass_9988!";
        let created = upsert_site_entry_in(
            &vroot,
            &sdir,
            "acme-portal",
            "ACME Portal",
            &["https://portal.acme.example/login".to_string(), "api.acme.example".to_string()],
            &[("username".to_string(), "alice@acme.example".to_string()), ("password".to_string(), secret_pw.to_string())],
            "Login via SSO button first.",
        )
        .unwrap();
        let created_json = serde_json::to_string(&created).unwrap();
        assert!(!created_json.contains(secret_pw), "upsert returned plaintext secret: {}", created_json);
        assert_eq!(created["slug"], "acme-portal");
        assert_eq!(created["title"], "ACME Portal");
        assert_eq!(created["allowed_hosts"], json!(["portal.acme.example", "api.acme.example"]));
        assert_eq!(created["fields"], json!(["password", "username"]));
        assert_eq!(created["notes"], "Login via SSO button first.");

        // Secret is actually encrypted and resolvable for allowed host
        assert_eq!(
            resolve_secret_for_origin_in(&vroot, &sdir, "acme-portal", "password", "https://portal.acme.example/app").unwrap(),
            secret_pw
        );

        // List returns metadata only, zero plaintext secrets
        let listed = list_site_entries_in(&vroot);
        assert_eq!(listed.len(), 1);
        let listed_str = serde_json::to_string(&listed).unwrap();
        assert!(!listed_str.contains(secret_pw), "list leaked plaintext secret!");

        // Delete removes both site playbook and encrypted secrets
        assert!(delete_site_entry_in(&vroot, &sdir, "acme-portal").unwrap());
        assert!(!delete_site_entry_in(&vroot, &sdir, "acme-portal").unwrap());
        assert!(list_site_entries_in(&vroot).is_empty());
        assert_eq!(get_secret_in(&sdir, "acme-portal", "password").unwrap(), None);

        let _ = fs::remove_dir_all(vroot.parent().unwrap());
    }
}
