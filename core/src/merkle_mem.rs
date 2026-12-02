//! Mnemosyne DAG: the claims of the Kerkis memory as a causal graph (Paper 104).
//!
//! A claim is one fact `(ent, att) = val` with the evidence it rests on and the claims it follows. Its `hash` is the
//! SHA-256 of the canonical JSON of every field except `hash` and `t`, so the same content always has the same hash and
//! a second append is a no-op. The claims live in an append-only log, `.penelope/kerkis/claims.wal`, one JSON object
//! per line, written under `claims.lock`. A process keeps one index of the log (by hash, by key, the children of each
//! key) and on every call reads only the bytes behind its read offset.
//!
//! Frontier and conflict. The frontier of a key `(ent, att)` is the set of its claims that no other claim of the same
//! key names as a parent. A key is in conflict when its frontier holds more than one distinct `val`: two writers that
//! did not know each other's claim wrote different values. The branches stay visible until a new claim names all of
//! them as `parents`. Without `parents` a claim follows the frontier claims of its own worker for that key, because a
//! writer is causally after its own writes; the claims of other workers are predecessors only when named.
//!
//! Evidence. A claim can name a file of the project (a relative path below the folder that holds `.penelope`) or a
//! stored attachment (`mitos://attachment/SHA` or `penelope-local://SHA`). For a file the server stores the SHA-256 of
//! its bytes at write time. The claim is stale when the file is gone or its hash differs today, or when the
//! attachment left the store. The hash of a file is cached by (path, mtime, size) and recomputed only when one of the
//! two changed, or when the mtime was less than 2 s older than the read (a rewrite of the same size in the same tick).

use crate::config::Ctx;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const WAL_DIR: &str = "kerkis";
const WAL_NAME: &str = "claims.wal";
const LOCK_NAME: &str = "claims.lock";
/// How many bytes before the read offset an index remembers, to notice a log that was replaced by another file.
const TAIL_CHECK: usize = 32;

pub const STALE: &str = "STALE";
pub const CONFLICT: &str = "CONFLICT";

#[derive(Clone, Debug, PartialEq)]
pub struct Claim {
    pub hash: String,
    pub ent: String,
    pub att: String,
    pub val: String,
    pub level: u8,
    /// Sorted, without duplicates.
    pub parents: Vec<String>,
    pub evidence_path: Option<String>,
    pub evidence_sha256: Option<String>,
    pub vclock: BTreeMap<String, u64>,
    pub worker: String,
    /// Seconds since the epoch. Not part of the hash.
    pub t: u64,
}

impl Claim {
    /// The canonical JSON the hash is taken over. Keys are inserted in alphabetical order, so the text does not depend
    /// on whether `serde_json` keeps insertion order.
    fn canonical(&self) -> String {
        let mut parents = self.parents.clone();
        parents.sort();
        parents.dedup();
        let mut vclock = Map::new();
        for (k, v) in &self.vclock {
            vclock.insert(k.clone(), json!(v));
        }
        let mut m = Map::new();
        m.insert("att".into(), json!(self.att));
        m.insert("ent".into(), json!(self.ent));
        m.insert("evidence_path".into(), json!(self.evidence_path));
        m.insert("evidence_sha256".into(), json!(self.evidence_sha256));
        m.insert("level".into(), json!(self.level));
        m.insert("parents".into(), json!(parents));
        m.insert("val".into(), json!(self.val));
        m.insert("vclock".into(), Value::Object(vclock));
        m.insert("worker".into(), json!(self.worker));
        Value::Object(m).to_string()
    }

    pub fn compute_hash(&self) -> String {
        crate::brief::sha256_hex(self.canonical().as_bytes())
    }

    pub fn json(&self) -> Value {
        json!({"hash": self.hash, "ent": self.ent, "att": self.att, "val": self.val, "level": self.level,
               "parents": self.parents, "evidence_path": self.evidence_path, "evidence_sha256": self.evidence_sha256,
               "vclock": self.vclock, "worker": self.worker, "t": self.t})
    }

    fn from_value(v: &Value) -> Option<Claim> {
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        let optional = |k: &str| match v.get(k) {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            Some(_) => None,
        };
        let parents: Vec<String> = v.get("parents")?.as_array()?.iter().map(|p| p.as_str().map(String::from)).collect::<Option<_>>()?;
        let vclock: BTreeMap<String, u64> = v.get("vclock")?.as_object()?.iter().map(|(k, n)| n.as_u64().map(|n| (k.clone(), n))).collect::<Option<_>>()?;
        let claim = Claim {
            hash: text("hash")?, ent: text("ent")?, att: text("att")?, val: text("val")?,
            level: u8::try_from(v.get("level")?.as_u64()?).ok().filter(|l| *l <= 3)?,
            parents, evidence_path: optional("evidence_path")?, evidence_sha256: optional("evidence_sha256")?,
            vclock, worker: text("worker")?, t: v.get("t").and_then(Value::as_u64).unwrap_or(0),
        };
        // A line whose hash does not match its content was damaged or forged: it is not a claim.
        (claim.hash == claim.compute_hash()).then_some(claim)
    }
}

/// What a caller gives to `append`.
#[derive(Clone, Debug, Default)]
pub struct ClaimInput {
    pub ent: String,
    pub att: String,
    pub val: String,
    pub level: u8,
    /// `None`: the frontier claims of the same worker for this key. `Some`: exactly these claims.
    pub parents: Option<Vec<String>>,
    /// A path inside the project or an attachment uri.
    pub evidence: Option<String>,
    pub worker: String,
}

/// Which open conflicts `conflicts` lists. `max_level` hides claims of a higher origin level, as the server does for
/// the notes of the person.
#[derive(Clone, Debug)]
pub struct ConflictFilter {
    pub ent: Option<String>,
    pub att: Option<String>,
    pub max_level: u8,
}

impl Default for ConflictFilter {
    fn default() -> Self {
        ConflictFilter { ent: None, att: None, max_level: 3 }
    }
}

/// One open conflict: the frontier claims of a key, with at least two distinct values.
#[derive(Clone, Debug)]
pub struct Conflict {
    pub ent: String,
    pub att: String,
    pub branches: Vec<Claim>,
}

type Key = (String, String);

#[derive(Default)]
struct DagIndex {
    /// Bytes of the log that are in the index: the end of the last complete line.
    offset: u64,
    /// The last bytes before `offset`; a replaced file does not match them.
    tail: Vec<u8>,
    claims: Vec<Claim>,
    by_hash: HashMap<String, usize>,
    by_key: HashMap<Key, Vec<usize>>,
    /// Per key: the hashes that a claim of this key names as a parent.
    children: HashMap<Key, HashSet<String>>,
}

impl DagIndex {
    fn insert(&mut self, claim: Claim) {
        if self.by_hash.contains_key(&claim.hash) {
            return;
        }
        let key = (claim.ent.clone(), claim.att.clone());
        let ix = self.claims.len();
        self.by_hash.insert(claim.hash.clone(), ix);
        let kids = self.children.entry(key.clone()).or_default();
        for p in &claim.parents {
            kids.insert(p.clone());
        }
        self.by_key.entry(key).or_default().push(ix);
        self.claims.push(claim);
    }

    /// The claims of `key` that no claim of the same key names as a parent, in log order, up to `max_level`.
    fn frontier(&self, key: &Key, max_level: u8) -> Vec<&Claim> {
        let Some(ids) = self.by_key.get(key) else { return Vec::new() };
        let kids = self.children.get(key);
        ids.iter().map(|i| &self.claims[*i]).filter(|c| c.level <= max_level && !kids.is_some_and(|k| k.contains(&c.hash))).collect()
    }

    fn get(&self, hash: &str) -> Option<&Claim> {
        self.by_hash.get(hash).map(|i| &self.claims[*i])
    }

    /// Reads the complete lines behind `offset`. A torn last line stays unread until it is closed. A log that became
    /// shorter, or whose bytes before `offset` changed, is read again from the start.
    fn refresh(&mut self, wal: &Path) {
        loop {
            let Ok(mut file) = fs::File::open(wal) else {
                *self = DagIndex::default();
                return;
            };
            let Ok(len) = file.metadata().map(|m| m.len()) else { return };
            if len < self.offset {
                *self = DagIndex::default();
                continue;
            }
            if len == self.offset {
                return;
            }
            let keep = self.tail.len() as u64;
            let start = self.offset - keep;
            let mut buf = Vec::with_capacity((len - start) as usize);
            if file.seek(SeekFrom::Start(start)).is_err() || file.take(len - start).read_to_end(&mut buf).is_err() {
                return;
            }
            if buf.len() < keep as usize || buf[..keep as usize] != self.tail[..] {
                *self = DagIndex::default();
                continue;
            }
            let fresh = &buf[keep as usize..];
            let Some(end) = fresh.iter().rposition(|b| *b == b'\n').map(|i| i + 1) else { return };
            for line in fresh[..end].split(|b| *b == b'\n') {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if let Some(claim) = serde_json::from_slice::<Value>(line).ok().as_ref().and_then(Claim::from_value) {
                    self.insert(claim);
                }
            }
            self.offset += end as u64;
            let upto = keep as usize + end;
            self.tail = buf[upto.saturating_sub(TAIL_CHECK)..upto].to_vec();
            return;
        }
    }
}

fn indexes() -> &'static Mutex<HashMap<PathBuf, DagIndex>> {
    static INDEXES: OnceLock<Mutex<HashMap<PathBuf, DagIndex>>> = OnceLock::new();
    INDEXES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn wal_dir(ctx: &Ctx) -> PathBuf {
    ctx.root.join(WAL_DIR)
}

/// Runs `f` on the index of this project's log after reading what other processes appended.
fn with_index<R>(ctx: &Ctx, f: impl FnOnce(&mut DagIndex, &Path) -> R) -> R {
    let wal = wal_dir(ctx).join(WAL_NAME);
    let mut all = indexes().lock().unwrap_or_else(|e| e.into_inner());
    let ix = all.entry(wal.clone()).or_default();
    ix.refresh(&wal);
    f(ix, &wal)
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ---------- evidence ----------

struct Stamped {
    mtime_ns: i128,
    size: u64,
    sha: String,
    runs: u32,
    /// When the bytes were read, in ns since the epoch.
    hashed_ns: i128,
}

/// A cache entry counts only when the mtime is at least this much older than the moment the bytes were read: a file
/// rewritten with the same size inside one timestamp tick has the same stat (git calls this "racy clean").
const RACY_NS: i128 = 2_000_000_000;

fn wall_ns() -> i128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i128).unwrap_or(0)
}

fn hash_cache() -> &'static Mutex<HashMap<PathBuf, Stamped>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Stamped>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mtime_ns(m: &fs::Metadata) -> i128 {
    match m.modified().ok().map(|t| t.duration_since(std::time::UNIX_EPOCH)) {
        Some(Ok(d)) => d.as_nanos() as i128,
        Some(Err(e)) => -(e.duration().as_nanos() as i128),
        None => 0,
    }
}

/// The SHA-256 of a file. The result is cached by (path, mtime in ns, size); the bytes are read again when the stat
/// changed or when the mtime is less than 2 s older than the moment of the last read. `None` for a missing file or a folder.
pub fn file_sha256(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok().filter(|m| m.is_file())?;
    let (mtime, size) = (mtime_ns(&meta), meta.len());
    let runs = {
        let cache = hash_cache().lock().unwrap_or_else(|e| e.into_inner());
        match cache.get(path) {
            Some(s) if s.mtime_ns == mtime && s.size == size && s.mtime_ns + RACY_NS <= s.hashed_ns => return Some(s.sha.clone()),
            Some(s) => s.runs,
            None => 0,
        }
    };
    let hashed_ns = wall_ns();
    let sha = crate::brief::sha256_hex(&fs::read(path).ok()?);
    hash_cache().lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_path_buf(), Stamped { mtime_ns: mtime, size, sha: sha.clone(), runs: runs + 1, hashed_ns });
    Some(sha)
}

/// How often `file_sha256` read the bytes of this path since the process started.
pub fn hash_runs(path: &Path) -> u32 {
    hash_cache().lock().unwrap_or_else(|e| e.into_inner()).get(path).map(|s| s.runs).unwrap_or(0)
}

fn attachment_sha(evidence: &str) -> Option<&str> {
    evidence.strip_prefix(crate::attach::URI_PREFIX).or_else(|| evidence.strip_prefix(crate::attach::LOCAL_PREFIX))
}

/// The folder a relative evidence path starts in: the project, one level above `.penelope`.
fn project_root(ctx: &Ctx) -> Option<&Path> {
    ctx.root.parent()
}

/// Turns the `evidence` argument into the stored pair (path or uri, sha256). A path must stay inside the project and
/// name an existing file; an attachment must be in the store.
fn resolve_evidence(ctx: &Ctx, evidence: &str) -> Result<(String, String), String> {
    let evidence = evidence.trim();
    if let Some(sha) = attachment_sha(evidence) {
        if !crate::attach::has(ctx, sha) {
            return Err(format!("evidence {} is not in the attachment store", evidence));
        }
        return Ok((evidence.to_string(), sha.to_string()));
    }
    let mut parts: Vec<String> = Vec::new();
    for c in Path::new(evidence).components() {
        match c {
            Component::Normal(p) => parts.push(p.to_string_lossy().to_string()),
            Component::CurDir => {}
            _ => return Err(format!("evidence {} must be a relative path inside the project, without ..", evidence)),
        }
    }
    if parts.is_empty() {
        return Err("evidence is empty".to_string());
    }
    let root = project_root(ctx).ok_or_else(|| "the memory folder has no project folder above it".to_string())?;
    let rel = parts.join("/");
    let file = root.join(&rel);
    // A link inside the project must not lead out of it.
    let (real_root, real_file) = (fs::canonicalize(root).map_err(|e| e.to_string())?, fs::canonicalize(&file).map_err(|_| format!("evidence {} is not a file", rel))?);
    if !real_file.starts_with(&real_root) {
        return Err(format!("evidence {} leaves the project folder", rel));
    }
    let sha = file_sha256(&file).ok_or_else(|| format!("evidence {} is not a readable file", rel))?;
    Ok((rel, sha))
}

/// Whether the evidence of a claim no longer holds: the file is gone or its bytes changed, or the attachment is
/// gone from the store. A claim without evidence is never stale.
pub fn is_stale(ctx: &Ctx, claim: &Claim) -> bool {
    let (Some(path), Some(sha)) = (&claim.evidence_path, &claim.evidence_sha256) else { return false };
    if let Some(att) = attachment_sha(path) {
        return !crate::attach::has(ctx, att);
    }
    let Some(root) = project_root(ctx) else { return true };
    match file_sha256(&root.join(path)) {
        Some(now) => now != *sha,
        None => true,
    }
}

// ---------- writing ----------

/// Appends one claim and returns it. A claim with the same content (same hash) already in the log is returned as it
/// is and nothing is written. Without `parents`, a claim that repeats the value, level and evidence of an own frontier
/// claim is that claim.
pub fn append(ctx: &Ctx, input: ClaimInput) -> Result<Claim, String> {
    append_with(ctx, input, 3, |_| Ok(()))
}

/// Like `append`, with two additions. Default parents and the "same claim" check only see own claims up to
/// `max_level`, so a claim of the person is never a default parent without `--allow-person`. `before_write` runs under
/// the lock once the hash is known and before the claim line is written; its error stops the call with nothing written
/// to the claim log, so a failure never leaves an orphaned claim.
pub fn append_with(ctx: &Ctx, input: ClaimInput, max_level: u8, before_write: impl FnOnce(&Claim) -> Result<(), String>) -> Result<Claim, String> {
    let (ent, att, val, worker) = (input.ent.trim().to_string(), input.att.trim().to_string(), input.val.trim().to_string(), input.worker.trim().to_string());
    if ent.is_empty() || att.is_empty() || val.is_empty() || worker.is_empty() {
        return Err("ent, att, val and worker must not be empty".to_string());
    }
    if input.level > 3 {
        return Err("level must be 0 to 3".to_string());
    }
    let (evidence_path, evidence_sha256) = match input.evidence.as_deref().filter(|e| !e.trim().is_empty()) {
        Some(e) => {
            let (p, h) = resolve_evidence(ctx, e)?;
            (Some(p), Some(h))
        }
        None => (None, None),
    };
    let dir = wal_dir(ctx);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    let _lock = crate::fslock::Lock::take(&dir, LOCK_NAME)?;
    with_index(ctx, |ix, wal| {
        let key = (ent.clone(), att.clone());
        let own_frontier = |ix: &DagIndex| -> Vec<Claim> { ix.frontier(&key, max_level).into_iter().filter(|c| c.worker == worker).cloned().collect() };
        let (parents, defaulted) = match &input.parents {
            Some(given) => {
                let mut p = given.clone();
                p.sort();
                p.dedup();
                if let Some(missing) = p.iter().find(|h| !ix.by_hash.contains_key(*h)) {
                    return Err(format!("unknown parent {}", missing));
                }
                (p, false)
            }
            None => {
                let mut p: Vec<String> = own_frontier(ix).into_iter().map(|c| c.hash).collect();
                p.sort();
                (p, true)
            }
        };
        if defaulted {
            if let Some(same) = own_frontier(ix).into_iter().find(|c| c.val == val && c.level == input.level && c.evidence_path == evidence_path && c.evidence_sha256 == evidence_sha256) {
                before_write(&same)?;
                return Ok(same);
            }
        }
        let mut vclock: BTreeMap<String, u64> = BTreeMap::new();
        for p in &parents {
            for (k, v) in &ix.claims[ix.by_hash[p]].vclock {
                let slot = vclock.entry(k.clone()).or_insert(0);
                *slot = (*slot).max(*v);
            }
        }
        *vclock.entry(worker.clone()).or_insert(0) += 1;
        let mut claim = Claim { hash: String::new(), ent, att, val, level: input.level, parents, evidence_path, evidence_sha256, vclock, worker, t: now() };
        claim.hash = claim.compute_hash();
        if let Some(existing) = ix.get(&claim.hash) {
            let existing = existing.clone();
            before_write(&existing)?;
            return Ok(existing);
        }
        before_write(&claim)?;
        // Under the lock every complete line is in the index, so bytes behind the offset are a torn line: close it.
        let torn = fs::metadata(wal).map(|m| m.len() > ix.offset).unwrap_or(false);
        let line = format!("{}{}\n", if torn { "\n" } else { "" }, claim.json());
        fs::OpenOptions::new().create(true).append(true).open(wal).and_then(|mut f| f.write_all(line.as_bytes()))
            .map_err(|e| format!("cannot write {}: {}", wal.display(), e))?;
        ix.refresh(wal);
        if ix.get(&claim.hash).is_none() {
            return Err("the claim was written but is not readable from the log".to_string());
        }
        Ok(claim)
    })
}

// ---------- reading ----------

pub fn get(ctx: &Ctx, hash: &str) -> Option<Claim> {
    with_index(ctx, |ix, _| ix.get(hash).cloned())
}

/// The claims of `(ent, att)` that no other claim of the key follows, in log order.
pub fn frontier(ctx: &Ctx, ent: &str, att: &str) -> Vec<Claim> {
    with_index(ctx, |ix, _| ix.frontier(&(ent.to_string(), att.to_string()), 3).into_iter().cloned().collect())
}

fn distinct_values(claims: &[&Claim]) -> usize {
    claims.iter().map(|c| c.val.as_str()).collect::<HashSet<_>>().len()
}

/// Whether the key `(ent, att)` has competing branches, claims above `max_level` not counted. One key, so it costs
/// the size of its frontier and not the size of the log.
pub fn key_conflict(ctx: &Ctx, ent: &str, att: &str, max_level: u8) -> bool {
    with_index(ctx, |ix, _| distinct_values(&ix.frontier(&(ent.to_string(), att.to_string()), max_level)) > 1)
}

/// Every open conflict that matches the filter, sorted by (ent, att).
pub fn conflicts(ctx: &Ctx, filter: &ConflictFilter) -> Vec<Conflict> {
    with_index(ctx, |ix, _| {
        if let (Some(ent), Some(att)) = (&filter.ent, &filter.att) {
            let key = (ent.clone(), att.clone());
            let front = ix.frontier(&key, filter.max_level);
            return if distinct_values(&front) > 1 { vec![Conflict { ent: key.0, att: key.1, branches: front.into_iter().cloned().collect() }] } else { Vec::new() };
        }
        let mut out: Vec<Conflict> = ix.by_key.keys()
            .filter(|k| filter.ent.as_ref().is_none_or(|e| *e == k.0) && filter.att.as_ref().is_none_or(|a| *a == k.1))
            .filter_map(|k| {
                let front = ix.frontier(k, filter.max_level);
                (distinct_values(&front) > 1).then(|| Conflict { ent: k.0.clone(), att: k.1.clone(), branches: front.into_iter().cloned().collect() })
            }).collect();
        out.sort_by(|a, b| (&a.ent, &a.att).cmp(&(&b.ent, &b.att)));
        out
    })
}

/// Whether `claim` is one of several competing branches of its key.
fn in_conflict(ctx: &Ctx, claim: &Claim, max_level: u8) -> bool {
    with_index(ctx, |ix, _| {
        let front = ix.frontier(&(claim.ent.clone(), claim.att.clone()), max_level);
        front.iter().any(|c| c.hash == claim.hash) && distinct_values(&front) > 1
    })
}

/// `STALE` and `CONFLICT` for the claim with this hash, in that order; empty for an unknown hash.
pub fn flags(ctx: &Ctx, hash: &str) -> Vec<&'static str> {
    flags_max(ctx, hash, 3)
}

/// Like `flags`, but claims above `max_level` do not count as a competing branch.
pub fn flags_max(ctx: &Ctx, hash: &str, max_level: u8) -> Vec<&'static str> {
    let Some(claim) = get(ctx, hash) else { return Vec::new() };
    let mut out = Vec::new();
    if is_stale(ctx, &claim) {
        out.push(STALE);
    }
    if in_conflict(ctx, &claim, max_level) {
        out.push(CONFLICT);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(tag: &str) -> (PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("penelope-merkle-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        (dir, ctx)
    }

    fn input(ent: &str, att: &str, val: &str, worker: &str) -> ClaimInput {
        ClaimInput { ent: ent.into(), att: att.into(), val: val.into(), level: 1, parents: None, evidence: None, worker: worker.into() }
    }

    fn wal_lines(ctx: &Ctx) -> Vec<String> {
        fs::read_to_string(wal_dir(ctx).join(WAL_NAME)).unwrap_or_default().lines().map(String::from).collect()
    }

    #[test]
    fn the_hash_is_over_a_canonical_text_and_the_same_content_is_one_claim() {
        let (dir, ctx) = project("hash");
        let a = append(&ctx, input("port", "number", "8080", "w1")).unwrap();
        let canonical = r#"{"att":"number","ent":"port","evidence_path":null,"evidence_sha256":null,"level":1,"parents":[],"val":"8080","vclock":{"w1":1},"worker":"w1"}"#;
        assert_eq!(a.canonical(), canonical);
        assert_eq!(a.hash, crate::brief::sha256_hex(canonical.as_bytes()));
        let again = append(&ctx, input("port", "number", "8080", "w1")).unwrap();
        assert_eq!(again.hash, a.hash);
        assert_eq!(wal_lines(&ctx).len(), 1, "a second append writes nothing");
        // The explicit form with the same parents is the same claim too, whatever the order of the parents.
        let mut other = a.clone();
        other.t = 99;
        assert_eq!(other.compute_hash(), a.hash, "t is not part of the hash");
        let (b, c) = (append(&ctx, input("x", "y", "1", "w2")).unwrap(), append(&ctx, input("x", "z", "1", "w2")).unwrap());
        let mut m1 = input("m", "n", "v", "w3");
        m1.parents = Some(vec![b.hash.clone(), c.hash.clone()]);
        let mut m2 = m1.clone();
        m2.parents = Some(vec![c.hash.clone(), b.hash.clone()]);
        let (h1, h2) = (append(&ctx, m1).unwrap(), append(&ctx, m2).unwrap());
        assert_eq!(h1.hash, h2.hash);
        assert_eq!(h1.parents, { let mut p = vec![b.hash.clone(), c.hash.clone()]; p.sort(); p });
        assert_eq!(wal_lines(&ctx).len(), 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_claim_is_stale_after_the_file_changes_and_not_after_a_touch() {
        let (dir, ctx) = project("stale");
        let file = dir.join("auth.rs");
        fs::write(&file, "fn login() {}\n").unwrap();
        let mut i = input("auth", "route", "login", "w1");
        i.evidence = Some("./auth.rs".into());
        let claim = append(&ctx, i).unwrap();
        assert_eq!(claim.evidence_path.as_deref(), Some("auth.rs"));
        assert_eq!(claim.evidence_sha256.as_deref(), Some(crate::brief::sha256_hex(b"fn login() {}\n").as_str()));
        assert!(flags(&ctx, &claim.hash).is_empty());
        // touch: the mtime moves, the bytes stay
        let f = fs::OpenOptions::new().write(true).open(&file).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(10)).unwrap();
        drop(f);
        assert!(flags(&ctx, &claim.hash).is_empty(), "a touch is not a change");
        assert!(hash_runs(&file) >= 2, "the new mtime made the server look at the bytes again");
        let runs = hash_runs(&file);
        assert!(!is_stale(&ctx, &claim));
        assert_eq!(hash_runs(&file), runs, "an unchanged stat is answered from the cache");
        fs::write(&file, "fn login() {}\nfn logout() {}\n").unwrap();
        assert_eq!(flags(&ctx, &claim.hash), vec![STALE]);
        fs::remove_file(&file).unwrap();
        assert_eq!(flags(&ctx, &claim.hash), vec![STALE], "a missing file is stale");
        // writing the claim again against the new file heals it
        fs::write(&file, "fn login() {}\nfn logout() {}\n").unwrap();
        let mut again = input("auth", "route", "login", "w1");
        again.evidence = Some("auth.rs".into());
        let fresh = append(&ctx, again).unwrap();
        assert_ne!(fresh.hash, claim.hash);
        assert!(flags(&ctx, &fresh.hash).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rewrite_of_the_same_size_in_the_same_tick_is_seen() {
        let (dir, _ctx) = project("racy");
        let file = dir.join("a.txt");
        fs::write(&file, "aaaa").unwrap();
        let stamp = fs::metadata(&file).unwrap().modified().unwrap();
        let first = file_sha256(&file).unwrap();
        // same size, same mtime to the nanosecond: the stat cannot tell
        fs::write(&file, "bbbb").unwrap();
        fs::OpenOptions::new().write(true).open(&file).unwrap().set_modified(stamp).unwrap();
        let second = file_sha256(&file).unwrap();
        assert_ne!(first, second, "a recent mtime is not trusted: the bytes are read again");
        assert_eq!(second, crate::brief::sha256_hex(b"bbbb"));
        // an old file is answered from the cache
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        fs::OpenOptions::new().write(true).open(&file).unwrap().set_modified(old).unwrap();
        file_sha256(&file).unwrap();
        let runs = hash_runs(&file);
        file_sha256(&file).unwrap();
        assert_eq!(hash_runs(&file), runs);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failing_before_write_hook_leaves_no_claim() {
        let (dir, ctx) = project("hook");
        let err = append_with(&ctx, input("a", "b", "c", "w1"), 3, |_| Err("log is not writable".to_string())).unwrap_err();
        assert!(err.contains("not writable"));
        assert!(wal_lines(&ctx).is_empty(), "nothing was written to the claim log");
        let ok = append_with(&ctx, input("a", "b", "c", "w1"), 3, |c| if c.hash.len() == 64 { Ok(()) } else { Err("no hash".into()) }).unwrap();
        assert_eq!(wal_lines(&ctx).len(), 1);
        assert!(get(&ctx, &ok.hash).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_parents_never_include_a_claim_above_the_visible_level() {
        let (dir, ctx) = project("visible");
        let mut person = input("a", "b", "mine", "w1");
        person.level = 3;
        let p3 = append(&ctx, person).unwrap();
        let low = append_with(&ctx, input("a", "b", "other", "w1"), 2, |_| Ok(())).unwrap();
        assert!(low.parents.is_empty(), "the level 3 claim is not a default parent");
        assert!(frontier(&ctx, "a", "b").iter().any(|c| c.hash == p3.hash), "it stays in the frontier");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn evidence_stays_inside_the_project_and_must_exist() {
        let (dir, ctx) = project("evidence");
        fs::write(dir.join("a.txt"), "a").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/b.txt"), "b").unwrap();
        fs::write(dir.parent().unwrap().join(format!("outside-{}.txt", std::process::id())), "o").unwrap();
        for bad in ["../outside.txt", "/etc/hostname", "sub/../../x", "missing.txt", "sub", ""] {
            let mut i = input("e", "a", "v", "w");
            i.evidence = Some(bad.into());
            if bad.is_empty() {
                assert!(append(&ctx, i).is_ok(), "an empty evidence is no evidence");
            } else {
                assert!(append(&ctx, i).is_err(), "{} must be refused", bad);
            }
        }
        #[cfg(unix)]
        {
            let outside = dir.parent().unwrap().join(format!("outside-{}.txt", std::process::id()));
            std::os::unix::fs::symlink(&outside, dir.join("link.txt")).unwrap();
            let mut i = input("e", "a", "v2", "w");
            i.evidence = Some("link.txt".into());
            assert!(append(&ctx, i).unwrap_err().contains("leaves the project"));
        }
        let mut ok = input("e", "b", "v", "w");
        ok.evidence = Some("sub/b.txt".into());
        assert_eq!(append(&ctx, ok).unwrap().evidence_path.as_deref(), Some("sub/b.txt"));
        let _ = fs::remove_file(dir.parent().unwrap().join(format!("outside-{}.txt", std::process::id())));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_attachment_is_stale_when_it_leaves_the_store() {
        let (dir, ctx) = project("attach");
        let att = crate::attach::store_text(&ctx, "bash", 1, "attachment body for the claim").unwrap();
        for uri in [att.uri(), att.local_uri()] {
            let mut i = input("log", &uri, "ok", "w");
            i.evidence = Some(uri.clone());
            let c = append(&ctx, i).unwrap();
            assert_eq!(c.evidence_sha256.as_deref(), Some(att.sha256.as_str()));
            assert!(flags(&ctx, &c.hash).is_empty());
        }
        let mut missing = input("log", "gone", "ok", "w");
        missing.evidence = Some(format!("mitos://attachment/{}", "0".repeat(64)));
        assert!(append(&ctx, missing).unwrap_err().contains("not in the attachment store"));
        let c = frontier(&ctx, "log", &att.uri()).remove(0);
        let _ = fs::remove_dir_all(ctx.root.join("attachments"));
        assert_eq!(flags(&ctx, &c.hash), vec![STALE]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_workers_with_different_values_conflict_and_equal_values_do_not() {
        let (dir, ctx) = project("conflict");
        let a = append(&ctx, input("server", "port", "8080", "w1")).unwrap();
        assert!(conflicts(&ctx, &ConflictFilter::default()).is_empty());
        let b = append(&ctx, input("server", "port", "3000", "w2")).unwrap();
        let found = conflicts(&ctx, &ConflictFilter::default());
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].ent.as_str(), found[0].att.as_str(), found[0].branches.len()), ("server", "port", 2));
        let mut vals: Vec<&str> = found[0].branches.iter().map(|c| c.val.as_str()).collect();
        vals.sort();
        assert_eq!(vals, ["3000", "8080"]);
        assert_eq!(flags(&ctx, &a.hash), vec![CONFLICT]);
        assert_eq!(flags(&ctx, &b.hash), vec![CONFLICT]);
        assert_eq!(frontier(&ctx, "server", "port").len(), 2);
        // a filter by key
        assert_eq!(conflicts(&ctx, &ConflictFilter { ent: Some("other".into()), ..Default::default() }).len(), 0);
        assert_eq!(conflicts(&ctx, &ConflictFilter { att: Some("port".into()), ..Default::default() }).len(), 1);
        // the same value from a third worker is one more branch, still the same two values
        append(&ctx, input("dns", "name", "same", "w1")).unwrap();
        append(&ctx, input("dns", "name", "same", "w2")).unwrap();
        assert_eq!(frontier(&ctx, "dns", "name").len(), 2);
        assert_eq!(conflicts(&ctx, &ConflictFilter { ent: Some("dns".into()), ..Default::default() }).len(), 0, "equal values are no conflict");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_merge_claim_with_both_parents_resolves_the_conflict() {
        let (dir, ctx) = project("merge");
        let a = append(&ctx, input("server", "port", "8080", "w1")).unwrap();
        let b = append(&ctx, input("server", "port", "3000", "w2")).unwrap();
        let mut merge = input("server", "port", "8080", "w3");
        merge.parents = Some(vec![a.hash.clone(), b.hash.clone()]);
        let m = append(&ctx, merge).unwrap();
        assert_eq!(m.parents.len(), 2);
        assert_eq!(m.vclock.get("w1"), Some(&1));
        assert_eq!(m.vclock.get("w2"), Some(&1));
        assert_eq!(m.vclock.get("w3"), Some(&1));
        assert!(conflicts(&ctx, &ConflictFilter::default()).is_empty());
        assert_eq!(frontier(&ctx, "server", "port").iter().map(|c| c.hash.clone()).collect::<Vec<_>>(), vec![m.hash.clone()]);
        assert!(flags(&ctx, &a.hash).is_empty(), "a superseded branch is history, not a conflict");
        // a new write by w1 alone does not know w2's claim only if it names the merge: it follows its own frontier, the merge is not its own
        let again = append(&ctx, input("server", "port", "9090", "w1")).unwrap();
        assert!(again.parents.is_empty(), "w1's own claim a is no longer on the frontier, the merge belongs to w3");
        assert_eq!(conflicts(&ctx, &ConflictFilter::default()).len(), 1);
        let mut unknown = input("server", "port", "1", "w1");
        unknown.parents = Some(vec!["f".repeat(64)]);
        assert!(append(&ctx, unknown).unwrap_err().contains("unknown parent"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worker_overwrites_itself_without_a_conflict() {
        let (dir, ctx) = project("own");
        let a = append(&ctx, input("server", "port", "8080", "w1")).unwrap();
        let b = append(&ctx, input("server", "port", "9090", "w1")).unwrap();
        assert_eq!(b.parents, vec![a.hash.clone()]);
        assert_eq!(b.vclock.get("w1"), Some(&2));
        assert!(conflicts(&ctx, &ConflictFilter::default()).is_empty());
        assert_eq!(frontier(&ctx, "server", "port").len(), 1);
        assert_eq!(frontier(&ctx, "server", "port")[0].val, "9090");
        // the old value written again is a new claim after the new one, not a no-op
        let c = append(&ctx, input("server", "port", "8080", "w1")).unwrap();
        assert_eq!(c.parents, vec![b.hash.clone()]);
        assert_ne!(c.hash, a.hash);
        assert_eq!(wal_lines(&ctx).len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_claim_above_the_level_limit_is_not_a_branch() {
        let (dir, ctx) = project("levels");
        append(&ctx, input("k", "a", "agent says", "w1")).unwrap();
        let mut person = input("k", "a", "person says", "w2");
        person.level = 3;
        let p = append(&ctx, person).unwrap();
        assert_eq!(conflicts(&ctx, &ConflictFilter::default()).len(), 1);
        assert!(conflicts(&ctx, &ConflictFilter { max_level: 2, ..Default::default() }).is_empty());
        assert_eq!(flags_max(&ctx, &p.hash, 3), vec![CONFLICT]);
        let agent = frontier(&ctx, "k", "a").into_iter().find(|c| c.level == 1).unwrap();
        assert!(flags_max(&ctx, &agent.hash, 2).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_torn_wal_line_is_closed_and_a_replaced_or_shortened_log_is_read_again() {
        let (dir, ctx) = project("torn");
        let a = append(&ctx, input("e", "a", "1", "w1")).unwrap();
        let wal = wal_dir(&ctx).join(WAL_NAME);
        let mut body = fs::read(&wal).unwrap();
        body.extend_from_slice(b"{\"hash\":\"x\",\"ent\":\"torn");
        fs::write(&wal, &body).unwrap();
        assert!(get(&ctx, &a.hash).is_some(), "the complete line is still there");
        let b = append(&ctx, input("e", "b", "2", "w1")).unwrap();
        assert!(get(&ctx, &b.hash).is_some() && get(&ctx, &a.hash).is_some());
        let lines = wal_lines(&ctx);
        assert_eq!(lines.len(), 3, "claim, closed torn line, claim");
        assert!(serde_json::from_str::<Value>(&lines[0]).is_ok() && serde_json::from_str::<Value>(&lines[2]).is_ok());
        // another writer appends a line behind our back
        let mut other = Claim { hash: String::new(), ent: "e".into(), att: "c".into(), val: "3".into(), level: 1, parents: vec![], evidence_path: None, evidence_sha256: None, vclock: BTreeMap::from([("w9".to_string(), 1)]), worker: "w9".into(), t: 5 };
        other.hash = other.compute_hash();
        let mut f = fs::OpenOptions::new().append(true).open(&wal).unwrap();
        f.write_all(format!("{}\n", other.json()).as_bytes()).unwrap();
        assert_eq!(get(&ctx, &other.hash).unwrap().val, "3", "only the new bytes were read");
        // a damaged line (hash does not match) is not a claim
        let mut forged = other.clone();
        forged.val = "forged".into();
        f.write_all(format!("{}\n", forged.json()).as_bytes()).unwrap();
        assert!(frontier(&ctx, "e", "c").iter().all(|c| c.val == "3"));
        // the file is replaced by a shorter one: the index starts again
        drop(f);
        let keep = format!("{}\n", other.json());
        fs::write(&wal, &keep).unwrap();
        assert!(get(&ctx, &a.hash).is_none() && get(&ctx, &other.hash).is_some());
        // a longer replacement with other bytes is noticed by the tail check (a replacement of the same size is not)
        let mut third = other.clone();
        third.val = "4 and a much longer value than before".into();
        third.hash = third.compute_hash();
        fs::write(&wal, format!("{}\n", third.json())).unwrap();
        assert!(get(&ctx, &third.hash).is_some() && get(&ctx, &other.hash).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The abort criterion of Paper 104: eight writers append 200 causally independent claims each, at the same time.
    /// None may be lost and no line may be broken.
    #[test]
    fn eight_threads_with_two_hundred_independent_claims_each_lose_nothing() {
        let (dir, ctx) = project("threads");
        let handles: Vec<_> = (0..8).map(|w| {
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                (0..200).map(|i| append(&ctx, input(&format!("ent{}", i), "att", &format!("value of worker {}", w), &format!("worker{}", w))).unwrap().hash).collect::<Vec<String>>()
            })
        }).collect();
        let hashes: Vec<String> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
        assert_eq!(hashes.len(), 1600);
        assert_eq!(hashes.iter().collect::<HashSet<_>>().len(), 1600, "1,600 distinct claims");
        let lines = wal_lines(&ctx);
        assert_eq!(lines.len(), 1600, "1,600 lines in the log");
        let on_disk: HashSet<String> = lines.iter().map(|l| Claim::from_value(&serde_json::from_str::<Value>(l).expect("no broken line")).expect("every line is a claim").hash).collect();
        assert_eq!(on_disk, hashes.iter().cloned().collect::<HashSet<_>>());
        for h in &hashes {
            assert!(get(&ctx, h).is_some(), "{} is in the index", h);
        }
        assert_eq!(with_index(&ctx, |ix, _| ix.claims.len()), 1600);
        // each of the 200 keys has 8 branches with 8 distinct values
        let all = conflicts(&ctx, &ConflictFilter::default());
        assert_eq!(all.len(), 200);
        assert!(all.iter().all(|c| c.branches.len() == 8));
        assert!(!wal_dir(&ctx).join(LOCK_NAME).exists(), "the lock is released");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A structure suite of our own: 200 stale, 200 conflicting and 200 clean cases. It is not the stale data set of
    /// Paper 39, which holds free text.
    #[test]
    fn a_structure_suite_of_600_cases_has_full_recall_and_precision() {
        let (dir, ctx) = project("suite");
        let (mut want_stale, mut want_conflict): (HashSet<String>, HashSet<String>) = (HashSet::new(), HashSet::new());
        let mut all: Vec<String> = Vec::new();
        for i in 0..200 {
            let file = dir.join(format!("stale{}.txt", i));
            fs::write(&file, format!("v1 of {}", i)).unwrap();
            let mut s = input(&format!("stale{}", i), "file", "content", "w1");
            s.evidence = Some(format!("stale{}.txt", i));
            let c = append(&ctx, s).unwrap();
            fs::write(&file, format!("version two of {}", i)).unwrap();
            want_stale.insert(c.hash.clone());
            all.push(c.hash);

            let (a, b) = (append(&ctx, input(&format!("conf{}", i), "port", "8080", "w1")).unwrap(), append(&ctx, input(&format!("conf{}", i), "port", "3000", "w2")).unwrap());
            want_conflict.insert(a.hash.clone());
            want_conflict.insert(b.hash.clone());
            all.push(a.hash);
            all.push(b.hash);

            let clean_file = dir.join(format!("clean{}.txt", i));
            fs::write(&clean_file, format!("same {}", i)).unwrap();
            let mut k = input(&format!("clean{}", i), "file", "content", "w1");
            k.evidence = Some(format!("clean{}.txt", i));
            let first = append(&ctx, k.clone()).unwrap();
            let mut k2 = k.clone();
            k2.val = "content, second look".into();
            let second = append(&ctx, k2).unwrap();
            all.push(first.hash);
            all.push(second.hash);
        }
        let (mut tp_s, mut fp_s, mut fn_s, mut tp_c, mut fp_c, mut fn_c) = (0, 0, 0, 0, 0, 0);
        for h in &all {
            let f = flags(&ctx, h);
            for (flag, want, tp, fp, fnn) in [(STALE, &want_stale, &mut tp_s, &mut fp_s, &mut fn_s), (CONFLICT, &want_conflict, &mut tp_c, &mut fp_c, &mut fn_c)] {
                match (f.contains(&flag), want.contains(h)) {
                    (true, true) => *tp += 1,
                    (true, false) => *fp += 1,
                    (false, true) => *fnn += 1,
                    (false, false) => {}
                }
            }
        }
        println!("structure suite: STALE tp {} fp {} fn {}; CONFLICT tp {} fp {} fn {}", tp_s, fp_s, fn_s, tp_c, fp_c, fn_c);
        assert_eq!((tp_s, fp_s, fn_s), (200, 0, 0), "STALE: recall and precision 100 percent");
        assert_eq!((tp_c, fp_c, fn_c), (400, 0, 0), "CONFLICT: every branch flagged, nothing else");
        assert_eq!(conflicts(&ctx, &ConflictFilter::default()).len(), 200);
        let _ = fs::remove_dir_all(&dir);
    }
}
