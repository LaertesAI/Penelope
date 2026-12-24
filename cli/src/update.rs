//! The updater. The server does not exist yet, so this module is a working client for the contract in
//! `docs/AUTOUPDATE.md` and a clear refusal when no address is set.
//!
//! The manifest is one JSON object per channel. The artifact is downloaded to the folder of the running binary, its
//! SHA-256 is checked, a minisign signature is checked in-process against the config key or the built-in release key, and the file is renamed over the old one. On Unix a
//! running binary can be replaced by a rename; Windows gets `penelope.new.exe` and needs a restart.

use crate::config::Ctx;
use serde_json::Value;
use std::fs;
use std::io::Read;

/// A three-part version as numbers plus optional prerelease tag. A prerelease such as `-beta.1` is lower than the
/// release with the same numbers, and `-beta.2` is newer than `-beta.1`.
pub fn version(text: &str) -> (u64, u64, u64, bool, String) {
    let clean = text.trim().trim_start_matches('v');
    let (core, pre) = clean.split_once('-').map(|(a, b)| (a, Some(b))).unwrap_or((clean, None));
    let mut parts = core.split('.').map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u64>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0), pre.is_none(), pre.unwrap_or("").to_string())
}

pub fn is_newer(remote: &str, local: &str) -> bool {
    version(remote) > version(local)
}

/// The release key built in at compile time from PENELOPE_RELEASE_PUBKEY. Empty when the variable was unset.
const RELEASE_PUBLIC_KEY: &str = match option_env!("PENELOPE_RELEASE_PUBKEY") {
    Some(key) => key,
    None => "",
};

/// The key of the user's global config wins; otherwise the built-in release key counts.
fn select_public_key<'a>(config_key: &'a str, builtin_key: &'a str) -> &'a str {
    let config_key = config_key.trim();
    if config_key.is_empty() { builtin_key.trim() } else { config_key }
}

/// Checks the minisign signature of the archive in-process. A key without a signature, a signature without a key
/// and a wrong signature are refused. With no key at all, an unsigned update is accepted as before. The signed comment
/// has to be `label`, so an old release or another platform cannot be offered under a new version number.
fn check_release_signature(bytes: &[u8], sig: Option<&str>, key: &str, label: &str) -> Result<(), String> {
    match (sig, key.trim().is_empty()) {
        (None, true) => Ok(()),
        (None, false) => Err("a public key is set, but the manifest has no signature. Nothing was installed.".to_string()),
        (Some(_), true) => Err("the manifest is signed, but no public key is set. Nothing was installed.".to_string()),
        (Some(sig), false) => {
            let key = key.trim();
            let public = if key.contains('\n') {
                minisign_verify::PublicKey::decode(key)
            } else {
                minisign_verify::PublicKey::from_base64(key)
            }
            .map_err(|e| format!("the public key is not valid: {}. Nothing was installed.", e))?;
            let signature = minisign_verify::Signature::decode(sig)
                .map_err(|e| format!("the signature is not valid: {}. Nothing was installed.", e))?;
            public
                .verify(bytes, &signature, true)
                .map_err(|e| format!("the signature does not match: {}. Nothing was installed.", e))?;
            if signature.trusted_comment().trim() != label {
                return Err(format!("the signature is for another release and not for \"{}\". Nothing was installed.", label));
            }
            Ok(())
        }
    }
}

/// The comment that scripts/sign-release.sh signs with the archive: `penelope VERSION FILE`.
fn release_label(version: &str, url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    format!("penelope {} {}", version, path.rsplit('/').next().unwrap_or(path))
}

fn sha256_hex(bytes: &[u8]) -> String {
    // A small SHA-256, so the updater has no dependency. The code follows FIPS 180-4.
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut data = bytes.to_vec();
    let bit_len = (data.len() as u64) * 8;
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) = (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1); d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a); h[1] = h[1].wrapping_add(b); h[2] = h[2].wrapping_add(c); h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e); h[5] = h[5].wrapping_add(f); h[6] = h[6].wrapping_add(g); h[7] = h[7].wrapping_add(hh);
    }
    h.iter().map(|n| format!("{:08x}", n)).collect()
}

const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const MAX_UPDATE_BYTES: usize = 128 * 1024 * 1024;
const ALLOWED_HTTPS_SUFFIXES: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

fn host_from_url(url: &str) -> Result<(bool, String), String> {
    let url = url.trim();
    let bad = || format!("the update address {:?} is refused: must use https:// on a trusted Laertes/GitHub host", url);
    let (secure, rest) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (true, rest),
        (None, Some(rest)) => (false, rest),
        _ => return Err(bad()),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains(char::is_whitespace) || url.chars().any(char::is_whitespace) {
        return Err(bad());
    }
    let host = match authority.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => authority,
    }.to_ascii_lowercase();
    if host.is_empty() {
        return Err(bad());
    }
    Ok((secure, host))
}

pub(crate) fn safe_update_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty update URL".to_string());
    }
    let (secure, host) = host_from_url(trimmed)?;
    let is_local = host == "localhost" || host == "127.0.0.1";
    if !secure && !is_local {
        return Err(format!("plain http:// updater URL is refused for non-local host {}", host));
    }
    if secure && !is_local {
        let trusted = ALLOWED_HTTPS_SUFFIXES.iter().any(|suf| host == *suf || host.ends_with(&format!(".{suf}")));
        if !trusted {
            return Err(format!("updater host {} is not in the trusted allowlist", host));
        }
    }
    Ok(trimmed.to_string())
}

pub(crate) fn resolve_redirect_url(base: &str, location: &str) -> Result<String, String> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err("redirect response contained an empty Location header".to_string());
    }
    let resolved = if loc.starts_with("https://") || loc.starts_with("http://") {
        loc.to_string()
    } else if loc.starts_with("//") {
        let scheme = base.split("://").next().unwrap_or("https");
        format!("{scheme}:{loc}")
    } else {
        let (scheme, after_scheme) = base
            .split_once("://")
            .ok_or_else(|| format!("invalid base URL for redirect: {base:?}"))?;
        let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() {
            return Err(format!("missing host in base URL: {base:?}"));
        }
        let origin = format!("{scheme}://{authority}");
        if loc.starts_with('/') {
            format!("{origin}{loc}")
        } else {
            let path_part = after_scheme.split(['?', '#']).next().unwrap_or("");
            let base_dir = match path_part.rfind('/') {
                Some(idx) if idx > authority.len() => &path_part[authority.len()..=idx],
                _ => "/",
            };
            format!("{origin}{base_dir}{loc}")
        }
    };
    safe_update_url(&resolved)
}

fn fetch_allowed_url(start_url: &str, timeout: std::time::Duration) -> Result<ureq::Response, String> {
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(timeout).build();
    let mut current = safe_update_url(start_url)?;
    for _ in 0..=5 {
        let resp = agent.get(&current).call().map_err(|e| e.to_string())?;
        if matches!(resp.status(), 301 | 302 | 303 | 307 | 308) {
            let loc = resp
                .header("location")
                .ok_or_else(|| format!("redirect {} from {} had no Location header", resp.status(), current))?;
            current = resolve_redirect_url(&current, loc)?;
            continue;
        }
        return Ok(resp);
    }
    Err(format!("too many redirects (>5) while fetching {}", start_url))
}

fn user_update_config() -> Value {
    let path = penelope_core::platform::penelope_home().join("config.json");
    let Ok(raw) = fs::read_to_string(path) else { return Value::Null; };
    serde_json::from_str(&raw).unwrap_or(Value::Null)
}

fn manifest_url(_ctx: &Ctx) -> Result<String, String> {
    // Security rule: read update settings strictly from user-global ~/.config/penelope/config.json,
    // never project .penelope/config.json which a cloned repo could control.
    let ucfg = user_update_config();
    let base = ucfg["update"]["url"].as_str().unwrap_or("").trim().to_string();
    if base.is_empty() {
        return Ok(String::new());
    }
    let channel = ucfg["update"]["channel"].as_str().unwrap_or("stable").trim();
    if channel.is_empty() || channel.contains(['/', '\\', '.']) {
        return Err("invalid update.channel in user config".to_string());
    }
    let url = if base.ends_with(".json") {
        base
    } else {
        format!("{}/{}.json", base.trim_end_matches('/'), channel)
    };
    safe_update_url(&url)
}

fn resolve_target_artifact(v: &Value, platform: &str) -> Result<(String, String, Option<String>), String> {
    if let Some(target) = v["targets"].as_object().and_then(|t| t.get(platform)) {
        let url = target["url"].as_str().ok_or_else(|| format!("target {} has no url", platform))?;
        let sha = target["sha256"].as_str().ok_or_else(|| format!("target {} has no sha256", platform))?.to_lowercase();
        let sig = target["signature"].as_str().or_else(|| v["signature"].as_str()).filter(|s| !s.is_empty()).map(str::to_string);
        return Ok((safe_update_url(url)?, sha, sig));
    }
    if let Some(p) = v["platform"].as_str() {
        if p != platform {
            return Err(format!("the manifest is for {}, this PC is {}", p, platform));
        }
    } else if v["targets"].is_object() {
        return Err(format!("the manifest has no release artifact for platform {}", platform));
    }
    let url = v["url"].as_str().ok_or("the manifest has no url")?;
    let sha = v["sha256"].as_str().ok_or("the manifest has no sha256. An update without a checksum is refused.")?.to_lowercase();
    let sig = v["signature"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    Ok((safe_update_url(url)?, sha, sig))
}

fn validate_archive_entry_name(name: &str) -> Result<&str, String> {
    let clean = name.trim_matches('\0').trim();
    if clean.is_empty() || clean.starts_with('/') || clean.starts_with('\\') || clean.contains('\\') || clean.contains('\0') {
        return Err(format!("unsafe archive entry path rejected: {:?}", name));
    }
    if clean.split('/').any(|seg| seg == "..") {
        return Err(format!("path traversal entry rejected: {:?}", name));
    }
    Ok(clean.rsplit('/').next().unwrap_or(clean))
}

fn extract_ustar_single_binary(tar_bytes: &[u8], expected_name: &str) -> Result<Vec<u8>, String> {
    let mut pos = 0usize;
    let mut found: Option<Vec<u8>> = None;
    while pos + 512 <= tar_bytes.len() {
        let hdr = &tar_bytes[pos..pos + 512];
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let name_end = hdr[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = std::str::from_utf8(&hdr[..name_end]).map_err(|_| "non-utf8 tar name")?;
        let prefix_end = hdr[345..500].iter().position(|&b| b == 0).unwrap_or(155);
        let prefix = std::str::from_utf8(&hdr[345..345 + prefix_end]).map_err(|_| "non-utf8 tar prefix")?;
        let full_name = if prefix.is_empty() { name.to_string() } else { format!("{}/{}", prefix, name) };
        let size_str = std::str::from_utf8(&hdr[124..136])
            .map_err(|_| "invalid tar size")?
            .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
        let size = if size_str.is_empty() { 0usize } else { usize::from_str_radix(size_str, 8).map_err(|_| "bad octal tar size")? };
        if size > MAX_UPDATE_BYTES {
            return Err("tar entry exceeds update size cap".to_string());
        }
        let kind = hdr[156];
        let base = validate_archive_entry_name(&full_name)?;
        pos += 512;
        let data_end = pos.checked_add(size).ok_or("tar size overflow")?;
        if data_end > tar_bytes.len() {
            return Err("truncated tar archive".to_string());
        }
        if (kind == b'0' || kind == 0) && base == expected_name {
            if found.is_some() {
                return Err(format!("duplicate binary '{}' in tar archive", expected_name));
            }
            found = Some(tar_bytes[pos..data_end].to_vec());
        } else if kind == b'1' || kind == b'2' {
            return Err("symlinks/hardlinks inside update archive are refused".to_string());
        }
        let padded = (size + 511) & !511;
        pos = pos.checked_add(padded).ok_or("tar padding overflow")?;
    }
    found.filter(|b| !b.is_empty()).ok_or_else(|| format!("binary '{}' not found inside .tar.gz archive", expected_name))
}

fn extract_zip_single_binary(bytes: &[u8], expected_name: &str) -> Result<Vec<u8>, String> {
    let mut arch = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("invalid zip archive: {e}"))?;
    let mut found: Option<Vec<u8>> = None;
    for i in 0..arch.len() {
        let entry = arch.by_index(i).map_err(|e| format!("zip read: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        if entry.is_symlink() {
            return Err("symlinks inside update zip archive are refused".to_string());
        }
        let raw_name = entry.name().map_err(|e| format!("zip entry name: {e}"))?.to_string();
        let base = validate_archive_entry_name(&raw_name)?.to_string();
        if base == expected_name {
            if entry.size() > MAX_UPDATE_BYTES as u64 {
                return Err("zip entry exceeds update size cap".to_string());
            }
            if found.is_some() {
                return Err(format!("duplicate binary '{}' in zip archive", expected_name));
            }
            let mut out = Vec::new();
            entry.take((MAX_UPDATE_BYTES + 1) as u64).read_to_end(&mut out).map_err(|e| e.to_string())?;
            if out.len() > MAX_UPDATE_BYTES {
                return Err("extracted binary exceeds size limit".to_string());
            }
            found = Some(out);
        }
    }
    found.filter(|b| !b.is_empty()).ok_or_else(|| format!("binary '{}' not found inside .zip archive", expected_name))
}

pub(crate) fn extract_single_binary(url: &str, bytes: &[u8], expected_name: &str) -> Result<Vec<u8>, String> {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
        let tar = penelope_core::triangle::protocol::gunzip_limited(bytes, MAX_UPDATE_BYTES)?;
        extract_ustar_single_binary(&tar, expected_name)
    } else if path.ends_with(".zip") {
        extract_zip_single_binary(bytes, expected_name)
    } else if bytes.is_empty() || bytes.len() > MAX_UPDATE_BYTES {
        Err("invalid update binary payload size".to_string())
    } else {
        Ok(bytes.to_vec())
    }
}

fn read_manifest_body(resp: ureq::Response) -> Result<String, String> {
    let mut bytes = Vec::new();
    resp.into_reader()
        .take((MAX_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err("the update manifest exceeds 1 MiB limit".to_string());
    }
    String::from_utf8(bytes).map_err(|e| format!("the update manifest is not valid UTF-8: {e}"))
}

/// Checks the manifest and says what would happen. No file is written.
pub fn check(ctx: &Ctx) -> Result<String, String> {
    let url = manifest_url(ctx)?;
    if url.is_empty() {
        return Ok("No update server is set. The blueprint is in docs/AUTOUPDATE.md.\n\
Set update.url in ~/.config/penelope/config.json, for example https://github.com/LaertesAI/Penelope/releases/latest/download, then run penelope update --check.".to_string());
    }
    let resp = fetch_allowed_url(&url, std::time::Duration::from_secs(20))
        .map_err(|e| format!("the update manifest could not be read from {}: {}", url, e))?;
    let body = read_manifest_body(resp)?;
    let v: Value = serde_json::from_str(&body).map_err(|e| format!("the manifest is no JSON: {}", e))?;
    let remote = v["version"].as_str().ok_or("the manifest has no version")?;
    let local = env!("CARGO_PKG_VERSION");
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let fits = resolve_target_artifact(&v, &platform).is_ok();
    Ok(format!("installed {} · newest {} · channel {} · platform {} {}\n{}\nmanifest: {}", local, remote,
               v["channel"].as_str().unwrap_or("stable"), platform, if fits { "(fits)" } else { "(no artifact for this platform)" },
               if is_newer(remote, local) { "an update is available: penelope update" } else { "this is the newest version" },
               url))
}

/// Downloads and installs the manifest from user-global `update.url`. Mandatory SHA-256 + safe archive extraction.
pub fn install(ctx: &Ctx) -> Result<String, String> {
    let url = manifest_url(ctx)?;
    if url.is_empty() {
        return Err("No update server is set in ~/.config/penelope/config.json.".to_string());
    }
    let resp = fetch_allowed_url(&url, std::time::Duration::from_secs(20))
        .map_err(|e| format!("the manifest could not be read: {}", e))?;
    let body = read_manifest_body(resp)?;
    let v: Value = serde_json::from_str(&body).map_err(|e| format!("the manifest is no JSON: {}", e))?;
    let remote = v["version"].as_str().ok_or("the manifest has no version")?;
    let local = env!("CARGO_PKG_VERSION");
    if !is_newer(remote, local) {
        return Ok(format!("no update: {} is not newer than {}", remote, local));
    }
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let (artifact, want, sig) = resolve_target_artifact(&v, &platform)?;
    let mut bytes = Vec::new();
    fetch_allowed_url(&artifact, std::time::Duration::from_secs(120))
        .map_err(|e| format!("the artifact could not be read: {}", e))?
        .into_reader().take((MAX_UPDATE_BYTES + 1) as u64).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_UPDATE_BYTES {
        return Err("update archive exceeds 128 MiB limit".to_string());
    }
    let got = sha256_hex(&bytes);
    if got != want {
        return Err(format!("the checksum does not match. Expected {}, got {}. Nothing was installed.", want, got));
    }
    let ucfg = user_update_config();
    let key = select_public_key(ucfg["update"]["public_key"].as_str().unwrap_or(""), RELEASE_PUBLIC_KEY);
    check_release_signature(&bytes, sig.as_deref(), key, &release_label(remote, &artifact))?;
    let expected_bin = if cfg!(windows) { "penelope.exe" } else { "penelope" };
    let bin_bytes = extract_single_binary(&artifact, &bytes, expected_bin)?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let new = if cfg!(windows) { exe.with_file_name("penelope.new.exe") } else { exe.with_file_name("penelope.new") };
    fs::write(&new, &bin_bytes).map_err(|e| format!("cannot write {}: {}", new.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&new, fs::Permissions::from_mode(0o755));
        let old = exe.with_file_name("penelope.old");
        let _ = fs::remove_file(&old);
        let _ = fs::rename(&exe, &old);
        if let Err(e) = fs::rename(&new, &exe) {
            let _ = fs::rename(&old, &exe);
            return Err(format!("the new binary could not replace the old one: {}. The old one is back.", e));
        }
        Ok(format!("installed {} over {}. The last binary is {}. Start penelope again.", remote, local, old.display()))
    }
    #[cfg(windows)]
    {
        Ok(format!("{} is downloaded. Windows cannot replace a running program: close Penelope, rename {} to penelope.exe, and start it again.", new.display(), new.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_the_checksum_are_exact() {
        assert!(is_newer("0.12.0", "0.11.9") && is_newer("1.0.0", "0.99.99") && !is_newer("0.11.0", "0.11.0"));
        assert!(!is_newer("0.12.0-beta.1", "0.12.0"));
        assert!(is_newer("0.12.0-beta.2", "0.12.0-beta.1"));
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(version("v1.2.3"), (1, 2, 3, true, String::new()));
        assert_eq!(version("0.12.0-beta.1"), (0, 12, 0, false, "beta.1".to_string()));
    }

    fn ustar_entry(name: &str, kind: u8, data: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; 512];
        let nb = name.as_bytes();
        hdr[..nb.len().min(100)].copy_from_slice(&nb[..nb.len().min(100)]);
        hdr[100..108].copy_from_slice(b"0000755\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let sz = format!("{:011o}\0", data.len());
        hdr[124..136].copy_from_slice(sz.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = kind;
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let cksum: u32 = hdr.iter().map(|&b| b as u32).sum();
        let cs = format!("{:06o}\0 ", cksum);
        hdr[148..156].copy_from_slice(cs.as_bytes());
        let mut out = Vec::from(hdr);
        out.extend_from_slice(data);
        while out.len() % 512 != 0 {
            out.push(0);
        }
        out
    }

    #[test]
    fn updater_enforces_host_allowlist_and_extracts_single_binary_safely() {
        assert!(safe_update_url("https://github.com/LaertesAI/Penelope/releases/download/v1/penelope-linux-x86_64.tar.gz").is_ok());
        assert!(safe_update_url("https://updates.laertes.ai/penelope/stable.json").is_err(), "the domain lapsed");
        assert!(safe_update_url("http://127.0.0.1:9000/stable.json").is_ok());
        assert!(safe_update_url("http://github.com/file.tar.gz").is_err());
        assert!(safe_update_url("https://evil.example/penelope.tar.gz").is_err());

        let m = serde_json::json!({
            "version": "1.0.0",
            "targets": {
                "linux-x86_64": { "url": "https://github.com/LaertesAI/Penelope/releases/download/v1.0.0/penelope-linux-x86_64.tar.gz", "sha256": "abc" }
            }
        });
        let (u, s, _) = resolve_target_artifact(&m, "linux-x86_64").unwrap();
        assert!(u.ends_with(".tar.gz") && s == "abc");
        assert!(resolve_target_artifact(&m, "plan9-mips").is_err());

        let mut tar = ustar_entry("penelope", b'0', b"ELF_BIN_OK");
        tar.extend_from_slice(&[0u8; 1024]);
        assert_eq!(extract_ustar_single_binary(&tar, "penelope").unwrap(), b"ELF_BIN_OK");

        let mut evil = ustar_entry("../penelope", b'0', b"EVIL");
        evil.extend_from_slice(&[0u8; 1024]);
        assert!(extract_ustar_single_binary(&evil, "penelope").is_err());

        let mut link = ustar_entry("penelope", b'2', b"");
        link.extend_from_slice(&[0u8; 1024]);
        assert!(extract_ustar_single_binary(&link, "penelope").is_err());

        assert_eq!(
            resolve_redirect_url(
                "https://github.com/LaertesAI/Penelope/releases/download/v1/penelope.tar.gz",
                "https://objects.githubusercontent.com/github-production-release-asset/123"
            ).unwrap(),
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        );
        assert!(
            resolve_redirect_url(
                "https://github.com/LaertesAI/Penelope/releases/download/v1/penelope.tar.gz",
                "https://evil.example/payload.tar.gz"
            ).is_err()
        );
        assert!(
            resolve_redirect_url(
                "https://github.com/LaertesAI/Penelope/releases/download/v1/penelope.tar.gz",
                "http://github.com/downgrade.tar.gz"
            ).is_err()
        );
        assert_eq!(
            resolve_redirect_url(
                "https://github.com/penelope/stable.json",
                "/penelope/v0.13.1/penelope.tar.gz"
            ).unwrap(),
            "https://github.com/penelope/v0.13.1/penelope.tar.gz"
        );
    }

    #[test]
    fn manifest_read_is_capped() {
        let big = format!("{{\"version\":\"9.9.9\",\"pad\":\"{}\"}}", "x".repeat(MAX_MANIFEST_BYTES + 128));
        let (address, _) = penelope_core::llm::fake::serve(vec![
            (200, big),
            (200, r#"{"version":"9.9.9"}"#.to_string()),
        ]);
        let oversized = fetch_allowed_url(&format!("{}/manifest.json", address), std::time::Duration::from_secs(5)).unwrap();
        assert!(read_manifest_body(oversized).unwrap_err().contains("1 MiB"));
        let valid = fetch_allowed_url(&format!("{}/manifest.json", address), std::time::Duration::from_secs(5)).unwrap();
        assert!(read_manifest_body(valid).unwrap().contains("9.9.9"));

    }

    const TEST_KEY: &str = "RWSh8E6Bt9RjNCbKbQi4SVSLD4JOr38Ax3AFPL+2L3tXPnYb/QKieoB1";
    const WRONG_KEY: &str = "RWQBAgMEBQYHCEXL4YE6zdjyhJxVXMftuX6Zsi6XPZS6p+5FOAHk5GnD";
    const TEST_SIG: &str = "untrusted comment: signature from minisign secret key\nRUSh8E6Bt9RjNNZxx2Mlu+5hYgUMLUQjAFI+FMo6j6SiAbcIkQIq2vzjb5OIek88BW/krFE4LF5OC9ZnJ30S5Nr7nvP4ufjErQA=\ntrusted comment: penelope 9.9.9 penelope-linux-x86_64.tar.gz\nz1Qc/U/mSJ5ZVkugthek38Z89937SOa7dWZNXVrbSFR2er5IlZBgqzV9iv7q/9e+QZko1vQ332UH4qGEFi7hCg==";
    const LABEL: &str = "penelope 9.9.9 penelope-linux-x86_64.tar.gz";

    #[test]
    fn release_signature_is_checked_in_process() {
        let two_line = format!("untrusted comment: minisign public key\n{}\n", TEST_KEY);
        assert!(check_release_signature(b"test", Some(TEST_SIG), TEST_KEY, LABEL).is_ok());
        assert!(check_release_signature(b"test", Some(TEST_SIG), &two_line, LABEL).is_ok(), "two-line key form");
        assert!(check_release_signature(b"tesT", Some(TEST_SIG), TEST_KEY, LABEL).unwrap_err().contains("does not match"));
        assert!(check_release_signature(b"test", Some(TEST_SIG), WRONG_KEY, LABEL).is_err(), "wrong key");
        assert!(check_release_signature(b"test", None, TEST_KEY, LABEL).unwrap_err().contains("no signature"));
        assert!(check_release_signature(b"test", Some(TEST_SIG), "", LABEL).unwrap_err().contains("no public key"));
        assert!(check_release_signature(b"test", None, "", LABEL).is_ok(), "no key anywhere keeps unsigned updates");
        assert!(check_release_signature(b"test", Some(TEST_SIG), "not a key", LABEL).is_err());
        let url = "https://example.org/v9/penelope-linux-x86_64.tar.gz?x=1";
        assert_eq!(release_label("9.9.9", url), LABEL);
        let newer = check_release_signature(b"test", Some(TEST_SIG), TEST_KEY, &release_label("10.0.0", url));
        assert!(newer.unwrap_err().contains("another release"), "an old signed archive under a new version");
    }

    #[test]
    fn config_key_wins_over_built_in_key() {
        assert_eq!(select_public_key(TEST_KEY, WRONG_KEY), TEST_KEY);
        assert_eq!(select_public_key("", WRONG_KEY), WRONG_KEY);
        assert_eq!(select_public_key("  ", ""), "");
        assert!(check_release_signature(b"test", Some(TEST_SIG), select_public_key(WRONG_KEY, TEST_KEY), LABEL).is_err());
        assert!(check_release_signature(b"test", Some(TEST_SIG), select_public_key("", TEST_KEY), LABEL).is_ok());
        assert!(check_release_signature(b"test", None, select_public_key("", TEST_KEY), LABEL).is_err(), "built-in key refuses unsigned manifests");
    }
}
