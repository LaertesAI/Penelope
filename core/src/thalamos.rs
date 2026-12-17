//! Thalamos (θάλαμος) — Central Content-Addressed Object Store & Workspace Versioning.
//!
//! Designed for single-server and multi-Blob Kubernetes deployments where storing N full folder
//! copies wastes storage. Files are split/normalized into content-addressed SHA-256 compressed
//! objects (`objects/<ab>/<rest>.z`), tracked in immutable Merkle snapshots (`snapshots/<id>.json`),
//! coordinated via optimistic concurrency (`expected_head`) and soft path leases (`leases.json`),
//! and pruned by quota-aware garbage collection (`gc`) that sweeps expired temporary / comm-log
//! artifacts while preserving active workspace heads.

use crate::brief::sha256_hex;
use crate::fslock::{write_atomic, Lock};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_QUOTA_BYTES: u64 = 250 * 1024 * 1024 * 1024; // 250 GiB
pub const DEFAULT_TEMP_TTL_SECS: u64 = 86_400; // 24 h
pub const DEFAULT_LEASE_TTL_SECS: u64 = 300; // 5 min
pub const MAX_SINGLE_FILE_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB safety cap per file

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".svn",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
    "dist",
    "build",
    "thalamos",
];

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn thalamos_dir(store_root: &Path) -> PathBuf {
    if store_root.file_name().and_then(|s| s.to_str()) == Some("thalamos") {
        store_root.to_path_buf()
    } else {
        store_root.join("thalamos")
    }
}

pub fn safe_slug(raw: &str, kind: &str) -> Result<String, String> {
    let clean = raw.trim();
    if clean.is_empty() || clean.len() > 64 {
        return Err(format!("{kind} must be 1..=64 characters."));
    }
    if !clean
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "{kind} '{clean}' may only contain ASCII letters, digits, '-' or '_'."
        ));
    }
    Ok(clean.to_string())
}

pub fn normalize_rel_path(rel: &str) -> Result<String, String> {
    let raw = rel.trim().replace('\\', "/");
    if raw.is_empty() {
        return Err("empty relative path".into());
    }
    let p = Path::new(&raw);
    if p.is_absolute() {
        return Err(format!("absolute path rejected: '{raw}'"));
    }
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| format!("non-UTF8 path segment in '{raw}'"))?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(format!("invalid path segment '{s}' in '{raw}'"));
                }
                parts.push(s.to_string());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path traversal rejected: '{raw}'"));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!("empty normalized path: '{raw}'"));
    }
    Ok(parts.join("/"))
}

pub fn valid_sha256_hex(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_volatile_temp_rel(rel: &str) -> bool {
    rel.starts_with(".penelope/tmp/")
        || rel.starts_with(".penelope/cache/")
        || rel.starts_with(".penelope/logs/")
        || rel.contains("/tmp/")
        || rel.ends_with(".tmp")
        || rel.ends_with(".comm.log")
        || rel.ends_with(".trace.jsonl")
}

fn is_sensitive_skip_rel(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let name = Path::new(&lower)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    name == "auth.json"
        || name == ".env"
        || name.starts_with(".env.")
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.ends_with(".p12")
        || lower.starts_with(".penelope/vault")
        || lower.starts_with(".penelope/approvals")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThalamosConfig {
    pub version: u32,
    pub max_bytes: u64,
    pub temp_ttl_secs: u64,
    pub created_at: u64,
}

impl Default for ThalamosConfig {
    fn default() -> Self {
        Self {
            version: 1,
            max_bytes: DEFAULT_QUOTA_BYTES,
            temp_ttl_secs: DEFAULT_TEMP_TTL_SECS,
            created_at: now_secs(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub mode: u32,
    #[serde(default)]
    pub mtime: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub id: String,
    pub parent: Option<String>,
    pub workspace: String,
    pub author: String,
    pub created_at: u64,
    pub tree_hash: String,
    pub files: BTreeMap<String, FileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceRef {
    pub workspace: String,
    pub head_snapshot: String,
    pub version: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PathLease {
    pub workspace: String,
    pub path: String,
    pub holder: String,
    pub acquired_at: u64,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotResult {
    pub snapshot_id: String,
    pub parent: Option<String>,
    pub workspace: String,
    pub version: u64,
    pub tree_hash: String,
    pub files_total: usize,
    pub files_changed: usize,
    pub chunks_written: usize,
    pub chunks_deduped: usize,
    pub bytes_logical: u64,
    pub bytes_stored_delta: u64,
    pub temp_skipped: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckoutReport {
    pub snapshot_id: String,
    pub target_dir: String,
    pub files_written: usize,
    pub bytes_written: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GcReport {
    pub snapshots_kept: usize,
    pub snapshots_pruned: usize,
    pub chunks_removed: usize,
    pub bytes_reclaimed: u64,
    pub bytes_used_after: u64,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushEntry {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub mode: u32,
    #[serde(default)]
    pub mtime: u64,
}

fn ensure_layout(base: &Path) -> Result<(), String> {
    for sub in ["objects", "snapshots", "refs"] {
        fs::create_dir_all(base.join(sub))
            .map_err(|e| format!("cannot create thalamos/{sub}: {e}"))?;
    }
    Ok(())
}

fn object_path(base: &Path, hash: &str) -> Result<PathBuf, String> {
    if !valid_sha256_hex(hash) {
        return Err(format!("invalid object hash '{hash}'"));
    }
    Ok(base.join("objects").join(&hash[..2]).join(format!("{}.z", &hash[2..])))
}

fn store_object_bytes(base: &Path, raw: &[u8]) -> Result<(String, bool, u64), String> {
    let hash = sha256_hex(raw);
    let obj_path = object_path(base, &hash)?;
    if obj_path.is_file() {
        return Ok((hash, false, 0));
    }
    if let Some(parent) = obj_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir object dir: {e}"))?;
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(raw)
        .map_err(|e| format!("zlib compress object: {e}"))?;
    let compressed = enc
        .finish()
        .map_err(|e| format!("zlib finish object: {e}"))?;
    let delta_bytes = compressed.len() as u64;
    write_atomic(&obj_path, &compressed).map_err(|e| format!("write object: {e}"))?;
    Ok((hash, true, delta_bytes))
}

pub fn store_raw_chunk_for_hash(
    store_root: &Path,
    expected_hash: &str,
    raw: &[u8],
) -> Result<bool, String> {
    if !valid_sha256_hex(expected_hash) {
        return Err(format!("invalid hash '{expected_hash}'"));
    }
    if raw.len() as u64 > MAX_SINGLE_FILE_BYTES {
        return Err(format!(
            "chunk exceeds MAX_SINGLE_FILE_BYTES ({} MiB)",
            MAX_SINGLE_FILE_BYTES / (1024 * 1024)
        ));
    }
    let actual = sha256_hex(raw);
    if actual != expected_hash {
        return Err(format!(
            "HASH_MISMATCH: expected {expected_hash}, got {actual}"
        ));
    }
    let base = thalamos_dir(store_root);
    ensure_layout(&base)?;
    let _lock = Lock::take(&base, "thalamos.lock")?;
    let (_, written, _) = store_object_bytes(&base, raw)?;
    Ok(written)
}

pub fn read_object_bytes(store_root: &Path, hash: &str) -> Result<Vec<u8>, String> {
    let base = thalamos_dir(store_root);
    let p = object_path(&base, hash)?;
    let compressed =
        fs::read(&p).map_err(|e| format!("missing object {hash} ({}): {e}", p.display()))?;
    let mut dec = ZlibDecoder::new(&compressed[..]);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)
        .map_err(|e| format!("corrupt compressed object {hash}: {e}"))?;
    let verified = sha256_hex(&out);
    if verified != hash {
        return Err(format!(
            "CORRUPT_OBJECT: {hash} decompressed to {verified}"
        ));
    }
    Ok(out)
}

fn load_config(base: &Path) -> ThalamosConfig {
    let path = base.join("config.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn init(store_root: &Path, max_bytes: Option<u64>) -> Result<ThalamosConfig, String> {
    let base = thalamos_dir(store_root);
    ensure_layout(&base)?;
    let _lock = Lock::take(&base, "thalamos.lock")?;
    let mut cfg = load_config(&base);
    if let Some(cap) = max_bytes {
        cfg.max_bytes = cap.max(1024 * 1024);
    }
    let raw = serde_json::to_vec_pretty(&cfg).map_err(|e| e.to_string())?;
    write_atomic(&base.join("config.json"), &raw).map_err(|e| format!("write config: {e}"))?;
    Ok(cfg)
}

fn ref_path(base: &Path, workspace: &str) -> PathBuf {
    base.join("refs").join(format!("{workspace}.json"))
}

pub fn load_ref(store_root: &Path, workspace: &str) -> Result<Option<WorkspaceRef>, String> {
    let ws = safe_slug(workspace, "workspace")?;
    let base = thalamos_dir(store_root);
    let p = ref_path(&base, &ws);
    if !p.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&p).map_err(|e| format!("read ref: {e}"))?;
    let parsed = serde_json::from_str(&raw).map_err(|e| format!("parse ref: {e}"))?;
    Ok(Some(parsed))
}

pub fn load_snapshot(store_root: &Path, snapshot_id: &str) -> Result<Snapshot, String> {
    let id = safe_slug(snapshot_id, "snapshot_id")?;
    let base = thalamos_dir(store_root);
    let p = base.join("snapshots").join(format!("{id}.json"));
    let raw = fs::read_to_string(&p)
        .map_err(|e| format!("snapshot '{id}' not found ({}): {e}", p.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse snapshot '{id}': {e}"))
}

fn load_leases_unlocked(base: &Path, now: u64) -> Vec<PathLease> {
    let p = base.join("leases.json");
    let raw = match fs::read_to_string(p) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let mut list: Vec<PathLease> = serde_json::from_str(&raw).unwrap_or_default();
    list.retain(|l| l.expires_at > now);
    list
}

fn save_leases_unlocked(base: &Path, leases: &[PathLease]) -> Result<(), String> {
    let raw = serde_json::to_vec_pretty(leases).map_err(|e| e.to_string())?;
    write_atomic(&base.join("leases.json"), &raw).map_err(|e| format!("write leases: {e}"))
}

pub fn acquire_lease(
    store_root: &Path,
    workspace: &str,
    rel_path: &str,
    holder: &str,
    ttl_secs: Option<u64>,
) -> Result<PathLease, String> {
    let ws = safe_slug(workspace, "workspace")?;
    let path = normalize_rel_path(rel_path)?;
    let actor = safe_slug(holder, "holder")?;
    let base = thalamos_dir(store_root);
    ensure_layout(&base)?;
    let _lock = Lock::take(&base, "thalamos.lock")?;
    let now = now_secs();
    let ttl = ttl_secs.unwrap_or(DEFAULT_LEASE_TTL_SECS).clamp(5, 86_400);
    let mut leases = load_leases_unlocked(&base, now);
    if let Some(existing) = leases
        .iter()
        .find(|l| l.workspace == ws && l.path == path && l.holder != actor)
    {
        return Err(format!(
            "LEASE_CONFLICT: '{ws}/{path}' is currently locked by '{}' until unix {}",
            existing.holder, existing.expires_at
        ));
    }
    leases.retain(|l| !(l.workspace == ws && l.path == path));
    let lease = PathLease {
        workspace: ws,
        path,
        holder: actor,
        acquired_at: now,
        expires_at: now + ttl,
    };
    leases.push(lease.clone());
    save_leases_unlocked(&base, &leases)?;
    Ok(lease)
}

pub fn release_lease(
    store_root: &Path,
    workspace: &str,
    rel_path: &str,
    holder: &str,
) -> Result<bool, String> {
    let ws = safe_slug(workspace, "workspace")?;
    let path = normalize_rel_path(rel_path)?;
    let actor = safe_slug(holder, "holder")?;
    let base = thalamos_dir(store_root);
    if !base.exists() {
        return Ok(false);
    }
    let _lock = Lock::take(&base, "thalamos.lock")?;
    let now = now_secs();
    let mut leases = load_leases_unlocked(&base, now);
    if let Some(other) = leases
        .iter()
        .find(|l| l.workspace == ws && l.path == path && l.holder != actor)
    {
        return Err(format!(
            "LEASE_HELD_BY_OTHER: '{ws}/{path}' is held by '{}'",
            other.holder
        ));
    }
    let before = leases.len();
    leases.retain(|l| !(l.workspace == ws && l.path == path && l.holder == actor));
    let removed = leases.len() < before;
    save_leases_unlocked(&base, &leases)?;
    Ok(removed)
}

pub fn active_leases(store_root: &Path, workspace: Option<&str>) -> Result<Vec<PathLease>, String> {
    let base = thalamos_dir(store_root);
    if !base.exists() {
        return Ok(Vec::new());
    }
    let ws_filter = match workspace {
        Some(w) if !w.trim().is_empty() => Some(safe_slug(w, "workspace")?),
        _ => None,
    };
    let now = now_secs();
    let list = load_leases_unlocked(&base, now);
    Ok(list
        .into_iter()
        .filter(|l| ws_filter.as_ref().map(|w| &l.workspace == w).unwrap_or(true))
        .collect())
}

pub fn compute_tree_hash(files: &BTreeMap<String, FileEntry>) -> String {
    let mut buf = String::new();
    for (rel, entry) in files {
        buf.push_str(rel);
        buf.push('\t');
        buf.push_str(&entry.sha256);
        buf.push('\t');
        buf.push_str(&entry.size.to_string());
        buf.push('\n');
    }
    sha256_hex(buf.as_bytes())
}

fn walk_workspace_files(
    root: &Path,
    canon_root: &Path,
    cur: &Path,
    out: &mut Vec<(String, PathBuf, u64)>,
) -> Result<(), String> {
    let rd = fs::read_dir(cur).map_err(|e| format!("read_dir {}: {e}", cur.display()))?;
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        // Reject / skip any symlink (prevents directory escape & infinite cycles)
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if meta.is_dir() {
            if SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            let Ok(canon_dir) = path.canonicalize() else { continue };
            if !canon_dir.starts_with(canon_root) {
                continue;
            }
            walk_workspace_files(root, canon_root, &path, out)?;
        } else if meta.is_file() {
            let Ok(rel) = path.strip_prefix(root) else { continue };
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            let norm = match normalize_rel_path(&rel_s) {
                Ok(n) => n,
                Err(_) => continue,
            };
            if is_sensitive_skip_rel(&norm) {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push((norm, path, mtime));
        }
    }
    Ok(())
}

pub fn plan_delta(store_root: &Path, want_hashes: &[String]) -> Result<Vec<String>, String> {
    let base = thalamos_dir(store_root);
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    for h in want_hashes {
        let low = h.trim().to_ascii_lowercase();
        if !valid_sha256_hex(&low) || !seen.insert(low.clone()) {
            continue;
        }
        let p = object_path(&base, &low)?;
        if !p.is_file() {
            missing.push(low);
        }
    }
    Ok(missing)
}

fn check_leases_and_head(
    base: &Path,
    ws: &str,
    author: &str,
    expected_head: Option<&str>,
    new_files: &BTreeMap<String, FileEntry>,
    now: u64,
) -> Result<(Option<WorkspaceRef>, Option<Snapshot>), String> {
    let cur_ref = {
        let p = ref_path(base, ws);
        if p.is_file() {
            let s = fs::read_to_string(&p).map_err(|e| format!("read ref: {e}"))?;
            Some(serde_json::from_str::<WorkspaceRef>(&s).map_err(|e| format!("parse ref: {e}"))?)
        } else {
            None
        }
    };
    if let Some(exp) = expected_head.map(str::trim).filter(|s| !s.is_empty()) {
        let actual = cur_ref
            .as_ref()
            .map(|r| r.head_snapshot.as_str())
            .unwrap_or("none");
        if actual != exp {
            return Err(format!(
                "CONFLICT: workspace '{ws}' head is '{actual}', expected '{exp}'. Pull and merge before committing."
            ));
        }
    }
    let prev_snap = match cur_ref.as_ref() {
        Some(r) => {
            let sp = base.join("snapshots").join(format!("{}.json", r.head_snapshot));
            fs::read_to_string(sp)
                .ok()
                .and_then(|s| serde_json::from_str::<Snapshot>(&s).ok())
        }
        None => None,
    };

    let leases = load_leases_unlocked(base, now);
    for lease in leases.iter().filter(|l| l.workspace == ws && l.holder != author) {
        let changed = match prev_snap.as_ref() {
            Some(prev) => prev.files.get(&lease.path).map(|f| &f.sha256) != new_files.get(&lease.path).map(|f| &f.sha256),
            None => new_files.contains_key(&lease.path),
        };
        if changed {
            return Err(format!(
                "LEASE_CONFLICT: path '{ws}/{}' changed by '{author}' while leased by '{}'",
                lease.path, lease.holder
            ));
        }
    }
    Ok((cur_ref, prev_snap))
}

fn commit_manifest_locked(
    base: &Path,
    ws: &str,
    author: &str,
    expected_head: Option<&str>,
    files: BTreeMap<String, FileEntry>,
    chunks_written: usize,
    chunks_deduped: usize,
    bytes_stored_delta: u64,
    temp_skipped: usize,
    now: u64,
) -> Result<SnapshotResult, String> {
    let (cur_ref, prev_snap) =
        check_leases_and_head(base, ws, author, expected_head, &files, now)?;

    let mut files_changed = 0usize;
    let mut bytes_logical = 0u64;
    for (rel, entry) in &files {
        bytes_logical += entry.size;
        let same_as_prev = prev_snap
            .as_ref()
            .and_then(|p| p.files.get(rel))
            .map(|old| old.sha256 == entry.sha256)
            .unwrap_or(false);
        if !same_as_prev {
            files_changed += 1;
        }
    }
    if let Some(prev) = prev_snap.as_ref() {
        for old_path in prev.files.keys() {
            if !files.contains_key(old_path) {
                files_changed += 1;
            }
        }
    }

    let cfg = load_config(base);
    let (bytes_used, _) = dir_bytes_and_files(&base.join("objects"));
    if bytes_stored_delta > 0 && bytes_used > cfg.max_bytes {
        return Err(format!(
            "THALAMOS_QUOTA_EXCEEDED: objects store uses {} bytes > max_bytes {} (run thalamos gc)",
            bytes_used, cfg.max_bytes
        ));
    }

    let tree_hash = compute_tree_hash(&files);
    let version = cur_ref.as_ref().map(|r| r.version + 1).unwrap_or(1);
    let parent = cur_ref.as_ref().map(|r| r.head_snapshot.clone());
    let snap_seed = format!(
        "{ws}:{version}:{tree_hash}:{}:{author}:{now}",
        parent.as_deref().unwrap_or("")
    );
    let snapshot_id = format!("s-{:06}-{}", version, &sha256_hex(snap_seed.as_bytes())[..12]);
    let snap = Snapshot {
        id: snapshot_id.clone(),
        parent: parent.clone(),
        workspace: ws.to_string(),
        author: author.to_string(),
        created_at: now,
        tree_hash: tree_hash.clone(),
        files,
    };
    let snap_bytes = serde_json::to_vec_pretty(&snap).map_err(|e| e.to_string())?;
    write_atomic(&base.join("snapshots").join(format!("{snapshot_id}.json")), &snap_bytes)
        .map_err(|e| format!("write snapshot: {e}"))?;

    let wref = WorkspaceRef {
        workspace: ws.to_string(),
        head_snapshot: snapshot_id.clone(),
        version,
        updated_at: now,
    };
    let ref_bytes = serde_json::to_vec_pretty(&wref).map_err(|e| e.to_string())?;
    write_atomic(&ref_path(base, ws), &ref_bytes).map_err(|e| format!("write ref: {e}"))?;

    Ok(SnapshotResult {
        snapshot_id,
        parent,
        workspace: ws.to_string(),
        version,
        tree_hash,
        files_total: snap.files.len(),
        files_changed,
        chunks_written,
        chunks_deduped,
        bytes_logical,
        bytes_stored_delta,
        temp_skipped,
    })
}

pub fn snapshot_dir(
    store_root: &Path,
    workspace: &str,
    source_dir: &Path,
    author: &str,
    expected_head: Option<&str>,
) -> Result<SnapshotResult, String> {
    let ws = safe_slug(workspace, "workspace")?;
    let actor = safe_slug(if author.trim().is_empty() { "local" } else { author }, "author")?;
    if !source_dir.is_dir() {
        return Err(format!("source folder '{}' does not exist", source_dir.display()));
    }
    let canon_root = source_dir
        .canonicalize()
        .map_err(|e| format!("canonicalize {}: {e}", source_dir.display()))?;
    let base = thalamos_dir(store_root);
    ensure_layout(&base)?;
    let _lock = Lock::take(&base, "thalamos.lock")?;
    let cfg = load_config(&base);
    let now = now_secs();

    let mut collected = Vec::new();
    walk_workspace_files(source_dir, &canon_root, source_dir, &mut collected)?;

    let mut files = BTreeMap::new();
    let mut chunks_written = 0usize;
    let mut chunks_deduped = 0usize;
    let mut bytes_stored_delta = 0u64;
    let mut temp_skipped = 0usize;

    for (rel, abs, mtime) in collected {
        if is_volatile_temp_rel(&rel) && now.saturating_sub(mtime) > cfg.temp_ttl_secs {
            temp_skipped += 1;
            continue;
        }
        let meta = fs::metadata(&abs).map_err(|e| format!("stat {}: {e}", abs.display()))?;
        if meta.len() > MAX_SINGLE_FILE_BYTES {
            return Err(format!(
                "file '{}' exceeds MAX_SINGLE_FILE_BYTES ({} MiB)",
                rel,
                MAX_SINGLE_FILE_BYTES / (1024 * 1024)
            ));
        }
        let raw = fs::read(&abs).map_err(|e| format!("read {}: {e}", abs.display()))?;
        let (hash, wrote, delta) = store_object_bytes(&base, &raw)?;
        if wrote {
            chunks_written += 1;
            bytes_stored_delta += delta;
        } else {
            chunks_deduped += 1;
        }
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o777
        };
        #[cfg(not(unix))]
        let mode = 0o644u32;

        files.insert(
            rel,
            FileEntry {
                sha256: hash,
                size: raw.len() as u64,
                mode,
                mtime,
            },
        );
    }

    commit_manifest_locked(
        &base,
        &ws,
        &actor,
        expected_head,
        files,
        chunks_written,
        chunks_deduped,
        bytes_stored_delta,
        temp_skipped,
        now,
    )
}

pub fn commit_entries(
    store_root: &Path,
    workspace: &str,
    author: &str,
    expected_head: Option<&str>,
    entries: &[PushEntry],
) -> Result<SnapshotResult, String> {
    let ws = safe_slug(workspace, "workspace")?;
    let actor = safe_slug(if author.trim().is_empty() { "remote" } else { author }, "author")?;
    let base = thalamos_dir(store_root);
    ensure_layout(&base)?;
    let _lock = Lock::take(&base, "thalamos.lock")?;
    let now = now_secs();

    let mut files = BTreeMap::new();
    let mut missing = Vec::new();
    for item in entries {
        let rel = normalize_rel_path(&item.path)?;
        if is_sensitive_skip_rel(&rel) {
            continue;
        }
        let h = item.sha256.trim().to_ascii_lowercase();
        if !object_path(&base, &h)?.is_file() {
            missing.push(h);
            continue;
        }
        files.insert(
            rel,
            FileEntry {
                sha256: h,
                size: item.size,
                mode: if item.mode == 0 { 0o644 } else { item.mode & 0o777 },
                mtime: if item.mtime == 0 { now } else { item.mtime },
            },
        );
    }
    if !missing.is_empty() {
        missing.sort();
        missing.dedup();
        return Err(format!("MISSING_CHUNKS:{}", missing.join(",")));
    }

    commit_manifest_locked(&base, &ws, &actor, expected_head, files, 0, entries.len(), 0, 0, now)
}

pub fn checkout_snapshot(
    store_root: &Path,
    snapshot_id: &str,
    target_dir: &Path,
) -> Result<CheckoutReport, String> {
    let snap = load_snapshot(store_root, snapshot_id)?;
    fs::create_dir_all(target_dir)
        .map_err(|e| format!("cannot create target dir {}: {e}", target_dir.display()))?;
    let canon_target = target_dir
        .canonicalize()
        .map_err(|e| format!("canonicalize target {}: {e}", target_dir.display()))?;

    let mut files_written = 0usize;
    let mut bytes_written = 0u64;
    for (rel, entry) in &snap.files {
        let norm = normalize_rel_path(rel)?;
        let raw = read_object_bytes(store_root, &entry.sha256)?;
        let out_path = target_dir.join(&norm);
        if let Some(rel_parent) = Path::new(&norm).parent() {
            let mut cur = target_dir.to_path_buf();
            for comp in rel_parent.components() {
                if let std::path::Component::Normal(seg) = comp {
                    cur.push(seg);
                    if let Ok(meta) = fs::symlink_metadata(&cur) {
                        if meta.file_type().is_symlink() {
                            return Err(format!("checkout escape rejected via symlink component in '{norm}'"));
                        }
                        if !meta.is_dir() {
                            return Err(format!("checkout parent is not a directory for '{norm}'"));
                        }
                    } else {
                        fs::create_dir(&cur).map_err(|e| format!("mkdir {}: {e}", cur.display()))?;
                    }
                }
            }
            let canon_parent = cur
                .canonicalize()
                .map_err(|e| format!("canonicalize {}: {e}", cur.display()))?;
            if !canon_parent.starts_with(&canon_target) {
                return Err(format!("checkout escape rejected for '{norm}'"));
            }
        }
        if let Ok(meta) = fs::symlink_metadata(&out_path) {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing to write through symlink '{norm}'"));
            }
        }
        write_atomic(&out_path, &raw).map_err(|e| format!("write {}: {e}", out_path.display()))?;
        files_written += 1;
        bytes_written += raw.len() as u64;
    }
    Ok(CheckoutReport {
        snapshot_id: snap.id,
        target_dir: target_dir.display().to_string(),
        files_written,
        bytes_written,
    })
}

fn dir_bytes_and_files(dir: &Path) -> (u64, usize) {
    let mut total_bytes = 0u64;
    let mut count = 0usize;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                let (b, c) = dir_bytes_and_files(&p);
                total_bytes += b;
                count += c;
            } else if let Ok(m) = fs::metadata(&p) {
                total_bytes += m.len();
                count += 1;
            }
        }
    }
    (total_bytes, count)
}

fn all_snapshots_unlocked(base: &Path) -> Vec<Snapshot> {
    let Ok(rd) = fs::read_dir(base.join("snapshots")) else {
        return Vec::new();
    };
    let mut list: Vec<Snapshot> = rd
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str::<Snapshot>(&s).ok())
        .collect();
    list.sort_by_key(|s| (s.created_at, s.id.clone()));
    list
}

fn all_head_ids_unlocked(base: &Path) -> HashSet<String> {
    let Ok(rd) = fs::read_dir(base.join("refs")) else {
        return HashSet::new();
    };
    rd.flatten()
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str::<WorkspaceRef>(&s).ok())
        .map(|r| r.head_snapshot)
        .collect()
}

pub fn gc(
    store_root: &Path,
    keep_last_per_workspace: usize,
    max_bytes_override: Option<u64>,
) -> Result<GcReport, String> {
    let base = thalamos_dir(store_root);
    ensure_layout(&base)?;
    let _lock = Lock::take(&base, "thalamos.lock")?;
    let cfg = load_config(&base);
    let max_bytes = max_bytes_override.unwrap_or(cfg.max_bytes);
    let keep_n = keep_last_per_workspace.max(1);

    let heads = all_head_ids_unlocked(&base);
    let all = all_snapshots_unlocked(&base);

    let mut by_ws: BTreeMap<String, Vec<Snapshot>> = BTreeMap::new();
    for s in all {
        by_ws.entry(s.workspace.clone()).or_default().push(s);
    }

    let mut keep_ids: HashSet<String> = heads.clone();
    let mut non_head_kept: Vec<Snapshot> = Vec::new();
    for (_ws, mut list) in by_ws {
        list.sort_by_key(|s| (s.created_at, s.id.clone()));
        let n = list.len();
        for (idx, s) in list.into_iter().enumerate() {
            let from_end = n - idx;
            if heads.contains(&s.id) || from_end <= keep_n {
                keep_ids.insert(s.id.clone());
                if !heads.contains(&s.id) {
                    non_head_kept.push(s);
                }
            }
        }
    }

    let mut snapshots_pruned = 0usize;
    if let Ok(rd) = fs::read_dir(base.join("snapshots")) {
        for e in rd.flatten() {
            let stem = e
                .path()
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if !keep_ids.contains(&stem) && fs::remove_file(e.path()).is_ok() {
                snapshots_pruned += 1;
            }
        }
    }

    let sweep_pass = |ids: &HashSet<String>| -> (usize, u64) {
        let mut reachable = HashSet::new();
        for s in all_snapshots_unlocked(&base) {
            if ids.contains(&s.id) {
                for f in s.files.values() {
                    reachable.insert(f.sha256.clone());
                }
            }
        }
        let mut removed = 0usize;
        let mut reclaimed = 0u64;
        if let Ok(prefixes) = fs::read_dir(base.join("objects")) {
            for pref_entry in prefixes.flatten() {
                let pref = pref_entry.file_name().to_string_lossy().to_string();
                let Ok(objs) = fs::read_dir(pref_entry.path()) else { continue };
                for obj in objs.flatten() {
                    let fname = obj.file_name().to_string_lossy().to_string();
                    let rest = fname.strip_suffix(".z").unwrap_or(&fname);
                    let full_hash = format!("{pref}{rest}");
                    if !reachable.contains(&full_hash) {
                        let sz = fs::metadata(obj.path()).map(|m| m.len()).unwrap_or(0);
                        if fs::remove_file(obj.path()).is_ok() {
                            removed += 1;
                            reclaimed += sz;
                        }
                    }
                }
            }
        }
        (removed, reclaimed)
    };

    let (mut chunks_removed, mut bytes_reclaimed) = sweep_pass(&keep_ids);
    let (mut bytes_used, _) = dir_bytes_and_files(&base.join("objects"));

    if bytes_used > max_bytes {
        non_head_kept.sort_by_key(|s| (s.created_at, s.id.clone()));
        for old in non_head_kept {
            if bytes_used <= max_bytes {
                break;
            }
            keep_ids.remove(&old.id);
            let p = base.join("snapshots").join(format!("{}.json", old.id));
            if fs::remove_file(p).is_ok() {
                snapshots_pruned += 1;
            }
            let (r2, b2) = sweep_pass(&keep_ids);
            chunks_removed += r2;
            bytes_reclaimed += b2;
            bytes_used = dir_bytes_and_files(&base.join("objects")).0;
        }
    }

    // Prune expired leases during GC as well
    let expired_clean = load_leases_unlocked(&base, now_secs());
    let _ = save_leases_unlocked(&base, &expired_clean);

    Ok(GcReport {
        snapshots_kept: keep_ids.len(),
        snapshots_pruned,
        chunks_removed,
        bytes_reclaimed,
        bytes_used_after: bytes_used,
        max_bytes,
    })
}

pub fn status(store_root: &Path) -> Value {
    let base = thalamos_dir(store_root);
    let cfg = load_config(&base);
    let snapshots = all_snapshots_unlocked(&base);
    let (objects_bytes, objects_count) = dir_bytes_and_files(&base.join("objects"));
    let refs_count = fs::read_dir(base.join("refs"))
        .map(|rd| rd.flatten().count())
        .unwrap_or(0);
    let mut logical_total = 0u64;
    let mut ref_heads = Vec::new();
    if let Ok(rd) = fs::read_dir(base.join("refs")) {
        for e in rd.flatten() {
            if let Ok(raw) = fs::read_to_string(e.path()) {
                if let Ok(r) = serde_json::from_str::<WorkspaceRef>(&raw) {
                    if let Ok(snap) = load_snapshot(store_root, &r.head_snapshot) {
                        logical_total += snap.files.values().map(|f| f.size).sum::<u64>();
                    }
                    ref_heads.push(r);
                }
            }
        }
    }
    let leases = load_leases_unlocked(&base, now_secs());
    let dedup_saved_pct = if logical_total > 0 && logical_total > objects_bytes {
        (((logical_total - objects_bytes) as f64 / logical_total as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    json!({
        "name": "thalamos",
        "initialized": base.exists(),
        "path": base.display().to_string(),
        "max_bytes": cfg.max_bytes,
        "objects_count": objects_count,
        "objects_bytes": objects_bytes,
        "logical_head_bytes": logical_total,
        "dedup_saved_pct": dedup_saved_pct,
        "snapshots_count": snapshots.len(),
        "workspaces_count": refs_count,
        "workspaces": ref_heads,
        "active_leases": leases,
    })
}

/// Computes normalized Merkle-churn recency weights in `[0.0, 1.0]` per workspace file path by walking recent
/// snapshots newest-first (following `parent` links when present) and short-circuiting identical `tree_hash` commits.
pub fn merkle_churn_weights(
    store_root: &Path,
    workspace: Option<&str>,
    max_snapshots: usize,
) -> BTreeMap<String, f64> {
    let base = thalamos_dir(store_root);
    let snap_dir = base.join("snapshots");
    if !snap_dir.is_dir() || max_snapshots == 0 {
        return BTreeMap::new();
    }

    let snaps = all_snapshots_unlocked(&base);
    if snaps.is_empty() {
        return BTreeMap::new();
    }

    let ws_filter = workspace.map(str::trim).filter(|s| !s.is_empty());
    let by_id: BTreeMap<&str, &Snapshot> = snaps.iter().map(|s| (s.id.as_str(), s)).collect();

    // Order head/relevant chains newest-first (either via workspace head ref or chronological tail).
    let mut chains: Vec<Vec<&Snapshot>> = Vec::new();
    if let Some(ws) = ws_filter {
        let mut chain = Vec::new();
        if let Ok(Some(wref)) = load_ref(store_root, ws) {
            let mut cur = by_id.get(wref.head_snapshot.as_str()).copied();
            let mut seen = HashSet::new();
            while let Some(snap) = cur {
                if chain.len() >= max_snapshots || !seen.insert(snap.id.as_str()) {
                    break;
                }
                chain.push(snap);
                cur = snap
                    .parent
                    .as_deref()
                    .and_then(|pid| by_id.get(pid).copied());
            }
        }
        if chain.is_empty() {
            chain = snaps
                .iter()
                .rev()
                .filter(|s| s.workspace == ws)
                .take(max_snapshots)
                .collect();
        }
        if !chain.is_empty() {
            chains.push(chain);
        }
    } else {
        let mut by_ws: BTreeMap<&str, Vec<&Snapshot>> = BTreeMap::new();
        for s in snaps.iter().rev() {
            let list = by_ws.entry(s.workspace.as_str()).or_default();
            if list.len() < max_snapshots {
                list.push(s);
            }
        }
        for (_, list) in by_ws {
            chains.push(list);
        }
    }

    let mut raw: BTreeMap<String, f64> = BTreeMap::new();
    const DECAY: f64 = 0.7;
    for chain in chains {
        for (step, pair) in chain.windows(2).enumerate() {
            let (newer, older) = (pair[0], pair[1]);
            if newer.tree_hash == older.tree_hash {
                continue;
            }
            let decay = DECAY.powi(step as i32);
            for (path, entry) in &newer.files {
                let changed = older
                    .files
                    .get(path)
                    .map(|prev| prev.sha256 != entry.sha256)
                    .unwrap_or(true);
                if changed {
                    *raw.entry(path.replace('\\', "/")).or_insert(0.0) += decay;
                }
            }
        }
    }

    let max_score = raw.values().copied().fold(0.0f64, f64::max);
    if max_score <= 0.0 {
        return BTreeMap::new();
    }
    for v in raw.values_mut() {
        *v = (*v / max_score).clamp(0.0, 1.0);
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("penelope-thalamos-{tag}-{nanos}"));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn multi_blob_snapshots_deduplicate_identical_chunks_and_compute_deltas() {
        let root = tmp_dir("dedup");
        let store = root.join("store");
        let ws1 = root.join("ws_blob1");
        let ws2 = root.join("ws_blob2");
        fs::create_dir_all(&ws1).unwrap();
        fs::create_dir_all(&ws2).unwrap();

        let shared_payload = "fn shared() -> i32 { 42 }\n".repeat(40);
        fs::write(ws1.join("shared.rs"), &shared_payload).unwrap();
        fs::write(ws1.join("app.rs"), "pub fn main() {}\n").unwrap();

        fs::write(ws2.join("shared.rs"), &shared_payload).unwrap();
        fs::write(ws2.join("app.rs"), "pub fn main() { println!(\"v2\"); }\n").unwrap();

        let r1 = snapshot_dir(&store, "blob-alpha", &ws1, "alpha", None).unwrap();
        assert_eq!(r1.files_total, 2);
        assert_eq!(r1.chunks_written, 2);
        assert_eq!(r1.chunks_deduped, 0);

        let r2 = snapshot_dir(&store, "blob-beta", &ws2, "beta", None).unwrap();
        assert_eq!(r2.files_total, 2);
        assert_eq!(r2.chunks_written, 1, "shared.rs must deduplicate across Blobs");
        assert_eq!(r2.chunks_deduped, 1);

        let shared_hash = sha256_hex(shared_payload.as_bytes());
        let unseen_hash = sha256_hex(b"never-stored-before");
        let missing = plan_delta(&store, &[shared_hash.clone(), unseen_hash.clone()]).unwrap();
        assert_eq!(missing, vec![unseen_hash]);

        let out = root.join("checkout");
        let co = checkout_snapshot(&store, &r2.snapshot_id, &out).unwrap();
        assert_eq!(co.files_written, 2);
        assert_eq!(fs::read_to_string(out.join("shared.rs")).unwrap(), shared_payload);

        let st = status(&store);
        assert_eq!(st["objects_count"], 3);
        assert_eq!(st["workspaces_count"], 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn optimistic_concurrency_rejects_stale_expected_head() {
        let root = tmp_dir("occ");
        let store = root.join("store");
        let ws = root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.txt"), "v1").unwrap();
        let s1 = snapshot_dir(&store, "proj", &ws, "alice", None).unwrap();

        fs::write(ws.join("a.txt"), "v2").unwrap();
        let s2 = snapshot_dir(&store, "proj", &ws, "bob", Some(&s1.snapshot_id)).unwrap();
        assert_eq!(s2.parent.as_deref(), Some(s1.snapshot_id.as_str()));

        fs::write(ws.join("a.txt"), "v3-stale").unwrap();
        let err = snapshot_dir(&store, "proj", &ws, "alice", Some(&s1.snapshot_id)).unwrap_err();
        assert!(err.starts_with("CONFLICT:"), "got {err}");
        let cur = load_ref(&store, "proj").unwrap().unwrap();
        assert_eq!(cur.head_snapshot, s2.snapshot_id);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leases_block_competing_writes_until_released_and_reject_traversal() {
        let root = tmp_dir("lease");
        let store = root.join("store");
        let ws = root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("mod.rs"), "v1").unwrap();
        let _ = snapshot_dir(&store, "teamrepo", &ws, "lead", None).unwrap();

        acquire_lease(&store, "teamrepo", "mod.rs", "blob1", Some(120)).unwrap();
        assert!(acquire_lease(&store, "teamrepo", "mod.rs", "blob2", Some(120)).is_err());

        fs::write(ws.join("mod.rs"), "v2-unauthorized").unwrap();
        let lease_err = snapshot_dir(&store, "teamrepo", &ws, "blob2", None).unwrap_err();
        assert!(lease_err.contains("LEASE_CONFLICT"), "{lease_err}");

        assert!(release_lease(&store, "teamrepo", "mod.rs", "blob2").is_err());
        assert!(release_lease(&store, "teamrepo", "mod.rs", "blob1").unwrap());
        let ok = snapshot_dir(&store, "teamrepo", &ws, "blob2", None).unwrap();
        assert_eq!(ok.version, 2);

        assert!(normalize_rel_path("../etc/passwd").is_err());
        assert!(normalize_rel_path("/etc/passwd").is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_removes_orphan_chunks_while_preserving_active_heads() {
        let root = tmp_dir("gc");
        let store = root.join("store");
        let ws = root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        init(&store, Some(2 * 1024 * 1024)).unwrap();

        fs::write(ws.join("f.txt"), "alpha-unique-body-11111").unwrap();
        let _ = snapshot_dir(&store, "repo", &ws, "u1", None).unwrap();
        fs::write(ws.join("f.txt"), "beta-unique-body-22222").unwrap();
        let _ = snapshot_dir(&store, "repo", &ws, "u1", None).unwrap();
        fs::write(ws.join("f.txt"), "gamma-unique-body-33333").unwrap();
        let s3 = snapshot_dir(&store, "repo", &ws, "u1", None).unwrap();

        let rep = gc(&store, 1, None).unwrap();
        assert_eq!(rep.snapshots_kept, 1);
        assert_eq!(rep.snapshots_pruned, 2);
        assert_eq!(rep.chunks_removed, 2);
        let head = load_snapshot(&store, &s3.snapshot_id).unwrap();
        let bytes = read_object_bytes(&store, &head.files["f.txt"].sha256).unwrap();
        assert_eq!(bytes, b"gamma-unique-body-33333");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quota_rejects_oversized_commit_and_checkout_blocks_symlink_dir() {
        let root = tmp_dir("sec");
        let store = root.join("store");
        let ws = root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        init(&store, Some(2 * 1024 * 1024)).unwrap();

        fs::write(ws.join("seed.txt"), "hello-seed").unwrap();
        let snap = snapshot_dir(&store, "secproj", &ws, "u1", None).unwrap();

        // Force tiny max_bytes directly in config.json to test quota rejection on next write.
        let cfg_path = thalamos_dir(&store).join("config.json");
        fs::write(&cfg_path, serde_json::to_vec_pretty(&ThalamosConfig { max_bytes: 16, ..Default::default() }).unwrap()).unwrap();
        fs::write(ws.join("more.txt"), "over-quota-payload-1234567890-abcdefg").unwrap();
        let err = snapshot_dir(&store, "secproj", &ws, "u1", None).unwrap_err();
        assert!(err.contains("THALAMOS_QUOTA_EXCEEDED"), "got {err}");

        // Reject checkout through pre-existing symlink parent before creating nested subdirs outside root.
        #[cfg(unix)]
        {
            let outside = root.join("outside");
            fs::create_dir_all(&outside).unwrap();
            let checkout_root = root.join("co_escape");
            fs::create_dir_all(&checkout_root).unwrap();
            std::os::unix::fs::symlink(&outside, checkout_root.join("sub")).unwrap();
            fs::write(ws.join("seed2.txt"), "x").unwrap();
            fs::create_dir_all(ws.join("sub/nested")).unwrap();
            fs::write(ws.join("sub/nested/p.txt"), "y").unwrap();
            fs::write(&cfg_path, serde_json::to_vec_pretty(&ThalamosConfig { max_bytes: 1024 * 1024, ..Default::default() }).unwrap()).unwrap();
            let s2 = snapshot_dir(&store, "secproj", &ws, "u1", None).unwrap();
            let co_err = checkout_snapshot(&store, &s2.snapshot_id, &checkout_root).unwrap_err();
            assert!(co_err.contains("symlink") || co_err.contains("escape"), "got {co_err}");
            assert!(!outside.join("nested").exists(), "must not create outside dir before rejection");
        }
        let _ = snap;
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merkle_churn_weights_prioritize_recent_edits_and_skip_unchanged_trees() {
        let root = tmp_dir("churn");
        let store = root.join("store");
        let ws = root.join("ws");
        fs::create_dir_all(ws.join("src")).unwrap();
        init(&store, None).unwrap();

        fs::write(ws.join("src/cold.rs"), "pub fn cold() {}\n").unwrap();
        fs::write(ws.join("src/old_edit.rs"), "pub fn v1() {}\n").unwrap();
        fs::write(ws.join("src/hot.rs"), "pub fn hot_v1() {}\n").unwrap();
        let _ = snapshot_dir(&store, "repo", &ws, "u1", None).unwrap();

        // Snapshot 2 edits old_edit.rs and hot.rs
        fs::write(ws.join("src/old_edit.rs"), "pub fn v2() {}\n").unwrap();
        fs::write(ws.join("src/hot.rs"), "pub fn hot_v2() {}\n").unwrap();
        let _ = snapshot_dir(&store, "repo", &ws, "u1", None).unwrap();

        // Snapshot 3 is an identical tree (should short-circuit cleanly)
        let _ = snapshot_dir(&store, "repo", &ws, "u1", None).unwrap();

        // Snapshot 4 edits hot.rs most recently
        fs::write(ws.join("src/hot.rs"), "pub fn hot_v3() {}\n").unwrap();
        let _ = snapshot_dir(&store, "repo", &ws, "u1", None).unwrap();

        let weights = merkle_churn_weights(&store, Some("repo"), 16);
        assert!(weights.get("src/cold.rs").is_none(), "unchanged file must have 0 churn: {weights:?}");
        let hot = *weights.get("src/hot.rs").expect("hot.rs should have churn weight");
        let old = *weights.get("src/old_edit.rs").expect("old_edit.rs should have churn weight");
        assert!((hot - 1.0).abs() < 1e-6, "most churned file normalizes to 1.0: {weights:?}");
        assert!(hot > old && old > 0.0, "recent hot={hot} must exceed older old={old}");

        let _ = fs::remove_dir_all(&root);
    }
}
