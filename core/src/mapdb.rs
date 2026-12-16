//! The memory map as a database: one SQLite file per memory folder (`index.db`) that says where each piece of
//! knowledge lives, so a model reads only what it needs.
//!
//! One row per note line (and per cluster log entry): waypoint, line number, origin level, size in tokens, time.
//! The words sit in an FTS5 table, ranked by bm25 with the waypoint path weighted 3 times the text. The read path
//! calls no model and no network and gives the same answer for the same store.
//!
//! The note files and the cluster logs stay the source of truth. The index is rebuilt from them at any time
//! (`penelope memory reindex`) and brought up to date by comparing the (mtime, size) of each file at the start of
//! every lookup, so a note written by an older binary or by hand is found too. Writers call `refresh` as well.
//!
//! Privacy: a note line is level 3 (person), a log entry has the `L` of its log line. A lookup without `person`
//! never returns a row above level 2, because the filter is part of the SQL query.

use crate::config::Ctx;
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const FILE: &str = "index.db";
const VERSION: i64 = 1;
/// Characters of a hit that stand first and second in a list.
const FULL_CHARS: usize = 200;
/// Characters of every other hit: the short key.
const KEY_CHARS: usize = 56;
/// Default size of a lookup answer in tokens (four characters each, as `timing::tokens`).
pub const DEFAULT_BUDGET: usize = 160;
const CANDIDATES: i64 = 60;

#[derive(Clone, Debug)]
pub struct Hit {
    /// What `open` takes: `wp#N` (project note), `g:wp#N` (shared note), `c:CLUSTER:LINE` (log entry).
    pub handle: String,
    /// The group label of a hit list: `wp`, `g:wp` or `c:CLUSTER`.
    pub label: String,
    /// The number inside the group: the note line or the log line.
    pub n: i64,
    pub level: u8,
    pub text: String,
    pub score: f64,
}

fn tok(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

fn stamp_of(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(m) => {
            let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
            format!("{}:{}", t, m.len())
        }
        Err(_) => String::new(),
    }
}

fn is_corrupt(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseCorrupt) | Some(rusqlite::ErrorCode::NotADatabase))
}

/// Removes the database and its journal files. A file that is already gone is no error; a file that cannot be removed
/// (open in another process on Windows, no rights) is.
fn wipe(dir: &Path) -> Result<(), String> {
    for suffix in ["", "-wal", "-shm"] {
        let path = dir.join(format!("{}{}", FILE, suffix));
        if let Err(e) = fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("cannot remove {}: {}", path.display(), e));
            }
        }
    }
    Ok(())
}

fn try_open(dir: &Path) -> rusqlite::Result<Connection> {
    fs::create_dir_all(dir).map_err(|_| rusqlite::Error::InvalidPath(dir.to_path_buf()))?;
    let mut conn = Connection::open(dir.join(FILE))?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    // a deleted line must not stay in a free page: the text of a forgotten note is level 3.
    // `secure_delete` and `synchronous` are per-connection settings so they must apply on fast-path opens too.
    let _ = conn.pragma_update(None, "secure_delete", "ON");
    let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap_or(0);
    if version == VERSION {
        // Fast path: schema already initialized — avoid taking an IMMEDIATE write lock on pure reads.
        return Ok(conn);
    }
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    // the version check and the table creation run under one write lock, so two first openers do not race
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != VERSION {
        tx.execute_batch("DROP TABLE IF EXISTS vocab; DROP TABLE IF EXISTS fts; DROP TABLE IF EXISTS node; DROP TABLE IF EXISTS src;")?;
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS src(path TEXT PRIMARY KEY, stamp TEXT NOT NULL, pos INTEGER NOT NULL DEFAULT 0, n INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS node(id INTEGER PRIMARY KEY, src TEXT NOT NULL, wp TEXT NOT NULL, n INTEGER NOT NULL,
                                         kind TEXT NOT NULL, level INTEGER NOT NULL, tok INTEGER NOT NULL, ts INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS node_src ON node(src);
         CREATE INDEX IF NOT EXISTS node_wp ON node(wp, n);
         CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(wp, text, tokenize='unicode61 remove_diacritics 2', prefix='4 5');
         CREATE VIRTUAL TABLE IF NOT EXISTS vocab USING fts5vocab(fts, 'row');",
    )?;
    if version != VERSION {
        tx.pragma_update(None, "user_version", VERSION)?;
    }
    tx.commit()?;
    Ok(conn)
}

fn purge(tx: &rusqlite::Transaction, src: &str) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM fts WHERE rowid IN (SELECT id FROM node WHERE src = ?1)", params![src])?;
    tx.execute("DELETE FROM node WHERE src = ?1", params![src])?;
    Ok(())
}

fn insert(tx: &rusqlite::Transaction, src: &str, wp: &str, n: i64, kind: &str, level: u8, ts: i64, text: &str) -> rusqlite::Result<()> {
    tx.execute("INSERT INTO node(src, wp, n, kind, level, tok, ts) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
               params![src, wp, n, kind, level as i64, tok(text) as i64, ts])?;
    let id = tx.last_insert_rowid();
    tx.execute("INSERT INTO fts(rowid, wp, text) VALUES (?1, ?2, ?3)", params![id, wp, text])?;
    Ok(())
}

fn read_lossy(path: &Path) -> Option<String> {
    fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// The waypoint id of a note file name: `rust__errors.md` is `rust/errors`, `start.md` the root.
fn wp_of(file: &str) -> Option<String> {
    let stem = file.strip_suffix(".md")?;
    Some(if stem == "start" { String::new() } else { stem.replace("__", "/") })
}

fn sync_notes(conn: &mut Connection, dir: &Path) -> rusqlite::Result<()> {
    let mut disk: HashMap<String, String> = HashMap::new();
    if let Ok(read) = fs::read_dir(dir.join("notes")) {
        for e in read.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".md") && !name.starts_with('.') {
                let stamp = stamp_of(&e.path());
                disk.insert(name, stamp);
            }
        }
    }
    let known_full: HashMap<String, (String, i64)> = {
        let mut st = conn.prepare("SELECT path, stamp, n FROM src WHERE path LIKE 'notes/%'")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, String>(1)?, r.get::<_, i64>(2)?))))?;
        rows.flatten().map(|(p, s)| (p.trim_start_matches("notes/").to_string(), s)).collect()
    };
    let known: HashMap<String, String> = known_full.iter().map(|(k, v)| (k.clone(), v.0.clone())).collect();
    let changed: Vec<&String> = disk.iter().filter(|(k, v)| known.get(*k) != Some(*v)).map(|(k, _)| k).collect();
    let gone: Vec<&String> = known.keys().filter(|k| !disk.contains_key(*k)).collect();
    if changed.is_empty() && gone.is_empty() {
        return Ok(());
    }
    let mut removed = !gone.is_empty();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for name in gone {
        purge(&tx, &format!("notes/{}", name))?;
        tx.execute("DELETE FROM src WHERE path = ?1", params![format!("notes/{}", name)])?;
    }
    let mut changed: Vec<&String> = changed;
    changed.sort();
    for name in changed {
        let src = format!("notes/{}", name);
        purge(&tx, &src)?;
        let Some(wp) = wp_of(name) else { continue };
        let path = dir.join("notes").join(name);
        let ts = fs::metadata(&path).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
        let body = read_lossy(&path).unwrap_or_default();
        let mut n = 0i64;
        for line in body.lines().filter_map(|l| l.strip_prefix("- ")) {
            n += 1;
            insert(&tx, &src, &wp, n, "note", 3, ts, line.trim())?;
        }
        if known_full.get(name).map(|(_, old)| n < *old).unwrap_or(false) {
            removed = true; // a line left the file: a forgotten note
        }
        tx.execute("INSERT OR REPLACE INTO src(path, stamp, pos, n) VALUES (?1, ?2, 0, ?3)", params![src, disk[name], n])?;
    }
    tx.commit()?;
    if removed {
        scrub(conn);
    }
    Ok(())
}

/// After text left the map (a forgotten note, a deleted file, a rewritten log): merge the FTS5 segments so the old
/// words are gone from them, and empty the write-ahead log. With `secure_delete` the freed pages are zeroed.
fn scrub(conn: &Connection) {
    let _ = conn.execute("INSERT INTO fts(fts) VALUES ('optimize')", []);
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
}

/// The title and the one-line text of a cluster log entry. An entry written by the Kerkis server has ENT, ATT and VAL
/// lines; an entry of a cluster is Markdown, so its words are kept as they are, on one line.
fn entry_text(raw: &str) -> (String, String) {
    let field = |k: &str| raw.lines().find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix(": "))).map(|v| v.trim().to_string());
    if let (Some(ent), Some(att), Some(val)) = (field("ENT"), field("ATT"), field("VAL")) {
        return (ent.clone(), format!("{} · {}: {}", ent, att, val));
    }
    let title = raw.lines().find_map(|l| l.trim().strip_prefix("## ")).map(|t| t.trim().to_string()).unwrap_or_default();
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: String = flat.chars().take(400).collect();
    (if title.is_empty() { text.chars().take(40).collect() } else { title }, text)
}

fn sync_logs(conn: &mut Connection, clusters: &Path) -> rusqlite::Result<()> {
    let mut disk: Vec<(String, u64, String)> = Vec::new();
    if let Ok(read) = fs::read_dir(clusters) {
        for e in read.flatten() {
            let path = e.path().join("memory.log");
            if let Ok(m) = fs::metadata(&path) {
                disk.push((e.file_name().to_string_lossy().to_string(), m.len(), head_hash(&path)));
            }
        }
    }
    disk.sort();
    let known: HashMap<String, (i64, String)> = {
        let mut st = conn.prepare("SELECT path, pos, stamp FROM src WHERE path LIKE 'clusters/%'")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, i64>(1)?, r.get::<_, String>(2)?))))?;
        rows.flatten().map(|(p, v)| (p.trim_start_matches("clusters/").to_string(), v)).collect()
    };
    // a log is read again when it grew or when its first bytes are not the ones indexed (a rewritten log)
    let todo: Vec<&(String, u64, String)> = disk.iter().filter(|(c, len, h)| known.get(c).map(|(pos, hash)| *pos as u64 != *len || hash != h).unwrap_or(true)).collect();
    let on_disk: HashSet<&String> = disk.iter().map(|(c, _, _)| c).collect();
    let gone: Vec<&String> = known.keys().filter(|c| !on_disk.contains(c)).collect();
    if todo.is_empty() && gone.is_empty() {
        return Ok(());
    }
    let mut removed = !gone.is_empty();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for c in gone {
        purge(&tx, &format!("clusters/{}", c))?;
        tx.execute("DELETE FROM src WHERE path = ?1", params![format!("clusters/{}", c)])?;
    }
    for (c, _, _) in todo {
        let src = format!("clusters/{}", c);
        // read the position again under the write lock: another process may have indexed these lines already
        let (mut pos, mut n, old_hash): (i64, i64, String) = tx.query_row("SELECT pos, n, stamp FROM src WHERE path = ?1", params![src],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap_or((0, 0, String::new()));
        let bytes = fs::read(clusters.join(c).join("memory.log")).unwrap_or_default();
        let hash = head_hash_of(&bytes);
        if (bytes.len() as i64) < pos || (pos > 0 && hash != old_hash) {
            purge(&tx, &src)?;
            removed = true;
            pos = 0;
            n = 0;
        }
        let rest = &bytes[pos as usize..];
        let end = rest.iter().rposition(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0);
        let complete = if end > 0 { &rest[..end - 1] } else { &rest[..0] };
        for raw in complete.split(|b| *b == b'\n').filter(|_| end > 0) {
            n += 1;
            let line = String::from_utf8_lossy(raw);
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
            let Some(body) = v["text"].as_str() else { continue };
            let level = v["L"].as_u64().unwrap_or(1).min(3) as u8;
            let (title, text) = entry_text(body);
            let ts = v["t"].as_i64().unwrap_or(0);
            tx.execute("INSERT INTO node(src, wp, n, kind, level, tok, ts) VALUES (?1, ?2, ?3, 'entry', ?4, ?5, ?6)", params![src, c, n, level as i64, tok(&text) as i64, ts])?;
            let id = tx.last_insert_rowid();
            tx.execute("INSERT INTO fts(rowid, wp, text) VALUES (?1, ?2, ?3)", params![id, format!("{} {}", c, title), text])?;
        }
        pos += end as i64;
        tx.execute("INSERT OR REPLACE INTO src(path, stamp, pos, n) VALUES (?1, ?2, ?3, ?4)", params![src, hash, pos, n])?;
    }
    tx.commit()?;
    if removed {
        scrub(conn);
    }
    Ok(())
}

/// A hash of the first 64 bytes of a file (FNV-1a), as text. An append leaves it as it was; a rewrite changes it.
fn head_hash_of(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes.iter().take(64) {
        h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

fn head_hash(path: &Path) -> String {
    use std::io::Read;
    let mut buf = [0u8; 64];
    let n = fs::File::open(path).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    head_hash_of(&buf[..n])
}

fn try_synced(dir: &Path, clusters: Option<&Path>) -> rusqlite::Result<Connection> {
    let mut conn = try_open(dir)?;
    sync_notes(&mut conn, dir)?;
    if let Some(c) = clusters {
        sync_logs(&mut conn, c)?;
    }
    Ok(conn)
}

/// The map of one memory folder, up to date. `clusters` is the folder of the cluster logs (the project memory only).
/// A file that is not a database or is corrupt is deleted and built again once from the notes and logs. `None` when the
/// folder cannot hold a database (read-only): callers fall back to the old search.
pub fn open_synced(dir: &Path, clusters: Option<&Path>) -> Option<Connection> {
    match try_synced(dir, clusters) {
        Ok(conn) => Some(conn),
        Err(e) if is_corrupt(&e) => {
            wipe(dir).ok()?;
            try_synced(dir, clusters).ok()
        }
        Err(_) => None,
    }
}

/// Brings the map of a memory folder up to date after a write. A failure only costs the speed-up: the next lookup
/// compares the files again.
pub fn refresh(dir: &Path) {
    let _ = open_synced(dir, None);
}

/// Deletes the database and builds it again from the notes and logs. Returns the number of rows, or the file that could
/// not be removed (open in another process, no rights) or the folder that could not be read.
pub fn reindex(ctx: &Ctx) -> Result<usize, String> {
    let mut rows = 0;
    for (dir, clusters) in sources(ctx) {
        wipe(&dir)?;
        match open_synced(&dir, clusters.as_deref()) {
            Some(conn) => rows += conn.query_row("SELECT count(*) FROM node", [], |r| r.get::<_, i64>(0)).unwrap_or(0) as usize,
            None => return Err(format!("cannot build the map in {}", dir.display())),
        }
    }
    Ok(rows)
}

fn sources(ctx: &Ctx) -> Vec<(PathBuf, Option<PathBuf>)> {
    vec![(ctx.root.join("memory"), Some(ctx.root.join("clusters"))), (crate::graph::shared_dir(ctx), None)]
}

const TERM_STOP: &[&str] = &[];
/// A query is cut to this many characters and this many distinct words before it reaches SQL.
const MAX_QUERY_CHARS: usize = 512;
const MAX_TERMS: usize = 12;

fn terms(query: &str) -> Vec<String> {
    let lower: String = query.chars().take(MAX_QUERY_CHARS).collect::<String>().to_lowercase();
    let mut out: Vec<String> = Vec::new();
    for w in lower.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() > 1) {
        if crate::graph::FIND_STOP.contains(&w) || TERM_STOP.contains(&w) || out.iter().any(|o| o == w) {
            continue;
        }
        out.push(w.to_string());
        if out.len() >= MAX_TERMS {
            break;
        }
    }
    out
}

fn stem(w: &str) -> String {
    w.chars().take(5).collect()
}

/// The hits of one database, best first. Candidates come from FTS5 (bm25, path weighted 3), then each is scored by the
/// share of the idf weight of the known query words that it holds. A word that occurs nowhere in the memory does not
/// count, so a synonym that the notes never use does not lower the score of the words that match.
fn search(conn: &Connection, scope: &str, query: &str, person: bool) -> Vec<Hit> {
    let words = terms(query);
    if words.is_empty() {
        return Vec::new();
    }
    let total: f64 = conn.query_row("SELECT count(*) FROM node", [], |r| r.get::<_, i64>(0)).unwrap_or(0) as f64;
    if total == 0.0 {
        return Vec::new();
    }
    let mut known: Vec<(String, f64)> = Vec::new();
    for w in &words {
        let prefix = w.chars().count() >= 5;
        let df: i64 = if prefix {
            let lo = stem(w);
            let hi = format!("{}\u{10ffff}", lo);
            conn.query_row("SELECT COALESCE(MAX(doc), 0) FROM vocab WHERE term >= ?1 AND term < ?2", params![lo, hi], |r| r.get(0)).unwrap_or(0)
        } else {
            conn.query_row("SELECT COALESCE(MAX(doc), 0) FROM vocab WHERE term = ?1", params![w], |r| r.get(0)).unwrap_or(0)
        };
        if df > 0 {
            known.push((w.clone(), (1.0 + total / df as f64).ln()));
        }
    }
    if known.is_empty() {
        return Vec::new();
    }
    let expr: Vec<String> = known.iter().map(|(w, _)| if w.chars().count() >= 5 { format!("\"{}\"*", stem(w)) } else { format!("\"{}\"", w) }).collect();
    let sql = "SELECT node.id, node.src, node.wp, node.n, node.kind, node.level, node.ts, fts.wp, fts.text, bm25(fts, 3.0, 1.0) \
               FROM fts JOIN node ON node.id = fts.rowid WHERE fts MATCH ?1 AND node.level <= ?2 ORDER BY bm25(fts, 3.0, 1.0) LIMIT ?3";
    let max_level = if person { 3 } else { 2 };
    let Ok(mut st) = conn.prepare(sql) else { return Vec::new() };
    type Row = (String, i64, String, u8, i64, String, String, f64);
    let rows: Vec<Row> = match st.query_map(params![expr.join(" OR "), max_level, CANDIDATES], |r| {
        Ok((r.get::<_, String>(1)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)? as u8, r.get::<_, i64>(6)?,
            r.get::<_, String>(7)?, r.get::<_, String>(8)?, r.get::<_, f64>(9)?))
    }) {
        Ok(it) => it.flatten().collect(),
        Err(_) => return Vec::new(),
    };
    let weight: f64 = known.iter().map(|(_, i)| i).sum();
    let mut scored: Vec<(f64, f64, i64, Hit)> = Vec::new();
    for (src, n, kind, level, ts, wp, text, bm) in rows {
        let hay = format!("{} {}", wp, text).to_lowercase();
        let have: Vec<&str> = hay.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        // a word in the waypoint path counts 1.5 times: the path says what the line is about, so a line under the
        // waypoint of the question beats a line elsewhere that holds one rare word of it
        let wp_words: Vec<String> = wp.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect();
        let is_in = |w: &str, set: &[&str]| set.iter().any(|h| *h == w) || (w.chars().count() >= 5 && set.iter().any(|h| h.starts_with(&stem(w))));
        let wp_refs: Vec<&str> = wp_words.iter().map(|s| s.as_str()).collect();
        let got: f64 = known.iter().map(|(w, i)| if is_in(w, &wp_refs) { 1.5 * i } else if is_in(w, &have) { *i } else { 0.0 }).sum();
        let cover = got / (1.5 * weight);
        let (label, handle) = if kind == "note" {
            let id = src.trim_start_matches("notes/").trim_end_matches(".md").replace("__", "/");
            let id = if id == "start" { String::new() } else { id };
            let shown = if id.is_empty() { "start".to_string() } else { id };
            if scope == "global" { (format!("g:{}", shown), format!("g:{}#{}", shown, n)) } else { (shown.clone(), format!("{}#{}", shown, n)) }
        } else {
            let c = src.trim_start_matches("clusters/").to_string();
            (format!("c:{}", c), format!("c:{}:{}", c, n))
        };
        scored.push(((cover * 1e6).round() / 1e6, bm, ts, Hit { handle, label, n, level, text, score: cover }));
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .then_with(|| b.2.cmp(&a.2)).then_with(|| a.3.handle.cmp(&b.3.handle)));
    let top = scored.first().map(|s| s.0).unwrap_or(0.0);
    let floor = (0.7 * top).max(0.33);
    scored.into_iter().filter(|s| s.0 >= floor).map(|s| s.3).collect()
}

/// The hits for a query over the project map, its cluster logs and the shared map.
pub fn hits(ctx: &Ctx, query: &str, person: bool) -> Vec<Hit> {
    let mut all: Vec<Hit> = Vec::new();
    for (dir, clusters) in sources(ctx) {
        let scope = if clusters.is_some() { "project" } else { "global" };
        if let Some(conn) = open_synced(&dir, clusters.as_deref()) {
            all.extend(search(&conn, scope, query, person));
        }
    }
    all.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.handle.cmp(&b.handle)));
    all
}

fn cut(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let head: String = flat.chars().take(max).collect();
    let head = match head.rfind(' ') { Some(i) if i > max / 2 => head[..i].to_string(), _ => head };
    format!("{}…", head.trim_end_matches([',', ';', ':', ' ']))
}

/// The answer text of a lookup: hits grouped by waypoint, best first, packed into `budget` tokens. The first two hits
/// carry their line, the rest a short key; when the budget is short a hit shrinks to its handle, and what does not fit
/// is counted. Open a handle with `open` for the whole line.
pub fn render(hits: &[Hit], budget: usize) -> String {
    if hits.is_empty() {
        return "unknown".to_string();
    }
    let mut room = (budget.max(20) * 4) as i64;
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    let mut shown = 0usize;
    for (i, h) in hits.iter().enumerate() {
        let want = if i < 2 { FULL_CHARS } else { KEY_CHARS };
        let mut piece = format!("{} {}", h.n, cut(&h.text, want));
        let new_group = !groups.iter().any(|g| g.0 == h.label);
        let overhead = if new_group { h.label.chars().count() as i64 + 3 } else { 3 };
        if piece.chars().count() as i64 + overhead > room {
            piece = format!("{} {}", h.n, cut(&h.text, KEY_CHARS));
        }
        if piece.chars().count() as i64 + overhead > room {
            piece = h.n.to_string();
        }
        if piece.chars().count() as i64 + overhead > room {
            break;
        }
        room -= piece.chars().count() as i64 + overhead;
        match groups.iter_mut().find(|g| g.0 == h.label) {
            Some(g) => g.1.push(piece),
            None => groups.push((h.label.clone(), vec![piece])),
        }
        shown += 1;
    }
    let mut out: Vec<String> = groups.iter().map(|(l, p)| format!("{}: {}", l, p.join(" | "))).collect();
    if shown < hits.len() {
        out.push(format!("+{} more", hits.len() - shown));
    }
    out.join("\n")
}

/// The built-in `memory_lookup` tool: compact hit list within a token budget.
pub fn lookup_text(ctx: &Ctx, query: &str, budget: usize, person: bool) -> String {
    render(&hits(ctx, query, person), budget)
}

/// The whole text behind handles: `wp#N` one note line, `wp` all lines of a waypoint (capped), `c:CLUSTER:LINE` a log
/// entry. A level 3 row is shown only with `person`.
pub fn open_text(ctx: &Ctx, handles: &[String], person: bool) -> String {
    let mut out: Vec<String> = Vec::new();
    for h in handles.iter().take(8) {
        out.push(open_one(ctx, h.trim(), person));
    }
    out.join("\n")
}

fn open_one(ctx: &Ctx, handle: &str, person: bool) -> String {
    let max_level = if person { 3 } else { 2 };
    let (global, body) = match handle.strip_prefix("g:") { Some(r) => (true, r), None => (false, handle) };
    let (src_dir, clusters) = if global { (crate::graph::shared_dir(ctx), None) } else { (ctx.root.join("memory"), Some(ctx.root.join("clusters"))) };
    let Some(conn) = open_synced(&src_dir, clusters.as_deref()) else { return format!("{}: unavailable", handle) };
    let (wp, n): (String, Option<i64>) = if let Some(rest) = body.strip_prefix("c:") {
        match rest.rsplit_once(':') {
            Some((c, l)) => (format!("clusters/{}", c), l.parse().ok()),
            None => return format!("{}: unknown", handle),
        }
    } else {
        match body.split_once('#') {
            Some((w, l)) => (format!("notes/{}.md", if w == "start" { "start".to_string() } else { w.replace('/', "__") }), l.parse().ok()),
            None => (format!("notes/{}.md", if body == "start" { "start".to_string() } else { body.replace('/', "__") }), None),
        }
    };
    let sql = "SELECT node.n, node.level, fts.text FROM fts JOIN node ON node.id = fts.rowid WHERE node.src = ?1 AND (?2 IS NULL OR node.n = ?2) ORDER BY node.n LIMIT 40";
    let Ok(mut st) = conn.prepare(sql) else { return format!("{}: unavailable", handle) };
    let rows: Vec<(i64, u8, String)> = match st.query_map(params![wp, n], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u8, r.get(2)?))) {
        Ok(it) => it.flatten().collect(),
        Err(_) => Vec::new(),
    };
    if rows.is_empty() {
        return format!("{}: unknown", handle);
    }
    let single = n.is_some();
    let mut lines: Vec<String> = Vec::new();
    let mut room = 1200 * 4usize;
    for (n, level, text) in rows {
        if level > max_level {
            return format!("{}: NOT shown, a note of the person (level 3)", handle);
        }
        if text.len() > room {
            break;
        }
        room -= text.len();
        lines.push(if single { text } else { format!("{} {}", n, text) });
    }
    if lines.is_empty() { format!("{}: too long, open one line", handle) } else if single { lines.join("\n") } else { format!("{}:\n{}", handle, lines.join("\n")) }
}

fn query_areas(conn: &Connection, max: usize, global: bool) -> Option<String> {
    let mut st = conn.prepare(
        "SELECT CASE WHEN instr(wp, '/') > 0 THEN substr(wp, 1, instr(wp, '/') - 1) ELSE wp END AS top, count(*) AS c FROM node \
         WHERE kind = 'note' GROUP BY top ORDER BY c DESC, top ASC LIMIT ?1",
    ).ok()?;
    let rows: Vec<(String, i64)> = st.query_map(params![max as i64], |r| Ok((r.get(0)?, r.get(1)?))).map(|it| it.flatten().collect()).unwrap_or_default();
    if rows.is_empty() {
        return None;
    }
    let list = rows.iter().map(|(t, c)| format!("{} {}", if t.is_empty() { "start" } else { t }, c)).collect::<Vec<_>>().join(", ");
    Some(if global { format!("shared: {}", list) } else { format!("project: {}", list) })
}

fn query_lessons(conn: &Connection, max_chars: usize) -> Vec<String> {
    let Ok(mut st) = conn.prepare("SELECT node.wp, fts.text FROM node JOIN fts ON fts.rowid = node.id WHERE node.kind = 'note' AND (node.wp = 'tools' OR node.wp LIKE 'tools/%') ORDER BY node.ts DESC, node.wp ASC, node.n DESC") else { return Vec::new() };
    let rows: Vec<(String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map(|it| it.flatten().collect()).unwrap_or_default();
    let mut kept: Vec<(HashSet<String>, String)> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    let mut used = 0usize;
    for (wp, text) in rows {
        let set: HashSet<String> = text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2).map(String::from).collect();
        let dup = kept.iter().any(|(k, _)| {
            let inter = k.intersection(&set).count() as f64;
            let union = k.union(&set).count().max(1) as f64;
            inter / union >= 0.7
        });
        if dup {
            continue;
        }
        let tail = wp.strip_prefix("tools/").unwrap_or("");
        let line = if tail.is_empty() { text.trim().to_string() } else { format!("{}: {}", tail, text.trim()) };
        if used + line.chars().count() + 1 > max_chars {
            continue;
        }
        used += line.chars().count() + 1;
        kept.push((set, line.clone()));
        out.push(line);
    }
    out
}

/// Opens each DB at most once and returns `(areas, lessons)` for `memory_digest`, or `None` if the project map cannot be opened.
pub fn digest_parts(ctx: &Ctx, max_areas: usize, max_lesson_chars: usize) -> Option<(String, Vec<String>)> {
    let mut area_parts = Vec::new();
    let project_conn = open_synced(&ctx.root.join("memory"), None)?;
    if let Some(a) = query_areas(&project_conn, max_areas, false) {
        area_parts.push(a);
    }
    let lessons = query_lessons(&project_conn, max_lesson_chars);
    drop(project_conn);
    if let Some(shared_conn) = open_synced(&crate::graph::shared_dir(ctx), None) {
        if let Some(a) = query_areas(&shared_conn, max_areas, true) {
            area_parts.push(a);
        }
    }
    Some((area_parts.join("; "), lessons))
}

/// The lines of a system prompt about the memory: the top-level areas with their note counts, most notes first, as one
/// line. No note text. Same store, same bytes, so the prompt prefix stays cached until a note changes.
pub fn areas(ctx: &Ctx, max: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (dir, clusters) in sources(ctx) {
        let global = clusters.is_none();
        let Some(conn) = open_synced(&dir, None) else { continue };
        if let Some(part) = query_areas(&conn, max, global) {
            parts.push(part);
        }
    }
    parts.join("; ")
}

/// The lessons of the `tools` waypoints as short lines for a prompt: the newest first, near duplicates dropped, at most
/// `max_chars` characters. The weaker model writes lessons unchecked, so the same lesson often appears twice.
pub fn lessons(ctx: &Ctx, max_chars: usize) -> Vec<String> {
    let Some(conn) = open_synced(&ctx.root.join("memory"), None) else { return Vec::new() };
    query_lessons(&conn, max_chars)
}

/// True when the map of the project folder can be opened. Callers that need it for the prompt fall back to the walk of
/// `Memory::recall` when it cannot (a read-only folder).
pub fn ready(ctx: &Ctx) -> bool {
    open_synced(&ctx.root.join("memory"), None).is_some()
}

/// The standing notes: every line of the shared memory, newest first, near duplicates dropped, at most `max_chars`
/// characters. A lasting rule of the person goes into every prompt, so it is kept short and listed once.
pub fn standing(ctx: &Ctx, max_chars: usize) -> Vec<String> {
    let Some(conn) = open_synced(&crate::graph::shared_dir(ctx), None) else { return Vec::new() };
    let Ok(mut st) = conn.prepare("SELECT fts.text FROM node JOIN fts ON fts.rowid = node.id WHERE node.kind = 'note' ORDER BY node.ts DESC, node.wp ASC, node.n DESC") else { return Vec::new() };
    let rows: Vec<String> = st.query_map([], |r| r.get(0)).map(|it| it.flatten().collect()).unwrap_or_default();
    let mut kept: Vec<HashSet<String>> = Vec::new();
    let (mut out, mut used) = (Vec::new(), 0usize);
    for text in rows {
        let text = text.trim().to_string();
        let set: HashSet<String> = text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2).map(String::from).collect();
        if kept.iter().any(|k| k.intersection(&set).count() as f64 / k.union(&set).count().max(1) as f64 >= 0.7) {
            continue;
        }
        let len = text.chars().count() + 3;
        if used + len > max_chars {
            continue;
        }
        used += len;
        kept.push(set);
        out.push(text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Memory;

    fn handles(hits: &[Hit]) -> Vec<String> {
        hits.iter().map(|h| h.handle.clone()).collect()
    }

    #[test]
    fn a_note_is_found_with_its_line_and_the_person_filter_is_part_of_the_query() {
        let (dir, ctx) = crate::graph::tests::filled("mapdb-find");
        let with = hits(&ctx, "rust errors anyhow", true);
        assert_eq!(handles(&with).first().map(String::as_str), Some("rust/errors#1"), "{:?}", with);
        assert!(with[0].text.contains("anyhow"));
        // notes are level 3: without the person flag nothing of them leaves
        assert!(hits(&ctx, "rust errors anyhow", false).iter().all(|h| h.level < 3), "no level 3 row without the flag");
        assert!(hits(&ctx, "plain English", false).is_empty(), "the shared rule is level 3 too");
        assert!(!hits(&ctx, "plain English", true).is_empty());
        // a cluster entry keeps its own level and its line number counts every line of the log
        let log = hits(&ctx, "parser owner", false);
        assert_eq!(handles(&log), vec!["c:c1-1:1".to_string()], "{:?}", log);
        assert!(log[0].text.contains("Anna"));
        assert!(hits(&ctx, "quantum chromodynamics", true).is_empty());
        assert_eq!(render(&[], 100), "unknown");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_map_follows_writes_edits_deletes_and_appended_log_lines_without_a_rebuild() {
        let (dir, ctx) = crate::graph::tests::filled("mapdb-sync");
        assert!(hits(&ctx, "kubernetes", true).is_empty());
        Memory::open(&ctx.root).note("ops/deploy", "Kubernetes rollouts go through the staging cluster first.");
        assert_eq!(handles(&hits(&ctx, "kubernetes staging", true)), vec!["ops/deploy#1".to_string()]);
        // a note file edited by hand, bypassing the writer
        let file = ctx.root.join("memory/notes/ops__deploy.md");
        fs::write(&file, "# ops/deploy\n\n- Helm charts live in deploy/charts.\n- Kubernetes rollouts need two approvals.\n").unwrap();
        assert_eq!(handles(&hits(&ctx, "helm charts", true)), vec!["ops/deploy#1".to_string()]);
        assert_eq!(handles(&hits(&ctx, "approvals", true)), vec!["ops/deploy#2".to_string()]);
        assert!(hits(&ctx, "staging", true).is_empty(), "the old line is gone");
        fs::remove_file(&file).unwrap();
        assert!(hits(&ctx, "helm charts", true).is_empty());
        // a log that grows is read from the old end; a line that is not JSON still counts as a line
        let log = ctx.root.join("clusters/c1-1/memory.log");
        let mut text = fs::read_to_string(&log).unwrap();
        text.push_str(&format!("{}\n", serde_json::json!({"t": 5, "C": "c1-1", "L": 1, "text": "ENT: gateway\nATT: port\nVAL: 8472"})));
        fs::write(&log, text).unwrap();
        assert_eq!(handles(&hits(&ctx, "gateway port", true)), vec!["c:c1-1:4".to_string()]);
        assert_eq!(hits(&ctx, "parser owner", true).len(), 1, "old entries are not indexed twice");
        // a shrunk log is read again from its start
        fs::write(&log, format!("{}\n", serde_json::json!({"t": 1, "C": "c1-1", "L": 1, "text": "ENT: only\nATT: one\nVAL: left"}))).unwrap();
        assert!(hits(&ctx, "gateway port", true).is_empty());
        assert_eq!(handles(&hits(&ctx, "only one", true)), vec!["c:c1-1:1".to_string()]);
        // a rebuild gives the same answers
        let before = handles(&hits(&ctx, "rust errors", true));
        reindex(&ctx).unwrap();
        assert_eq!(handles(&hits(&ctx, "rust errors", true)), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lookup_stays_inside_its_token_budget_and_degrades_to_short_keys_and_handles() {
        let (dir, ctx) = crate::graph::tests::fixture("mapdb-budget");
        let mut m = Memory::open(&ctx.root);
        for i in 0..40 {
            m.note("rust/errors", &format!("Rule {} about errors: wrap the failure with context number {} before it leaves the module, then log it once.", i, i));
        }
        for budget in [20usize, 40, 80, 160, 400] {
            let out = lookup_text(&ctx, "rust errors context", budget, true);
            assert!(tok(&out) <= budget + 8, "budget {} gave {} tokens: {}", budget, tok(&out), out);
            if budget >= 40 {
                assert!(out.contains("+") || out.lines().count() >= 1);
            }
        }
        let small = lookup_text(&ctx, "rust errors context", 40, true);
        assert!(small.contains("more"), "what does not fit is counted: {}", small);
        // the same store gives the same bytes
        assert_eq!(small, lookup_text(&ctx, "rust errors context", 40, true));
        // open takes the whole line; a waypoint without a line number takes all of them, capped
        assert!(open_text(&ctx, &["rust/errors#3".to_string()], true).starts_with("Rule 2 about errors"));
        assert!(open_text(&ctx, &["rust/errors".to_string()], true).contains("Rule 39"));
        assert!(open_text(&ctx, &["rust/errors#3".to_string()], false).contains("NOT shown"), "level 3 needs the person flag");
        assert!(open_text(&ctx, &["nowhere#1".to_string()], true).contains("unknown"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn standing_notes_and_lessons_list_a_near_duplicate_once() {
        let (dir, ctx) = crate::graph::tests::fixture("mapdb-lessons");
        let mut m = Memory::open(&ctx.root);
        m.note("tools/edit", "Read the file before an edit.");
        m.note("tools/edit", "Always read the file before you edit it.");
        m.note("tools/run", "Run cargo test with --release in this folder.");
        let lessons = lessons(&ctx, 450);
        assert_eq!(lessons.len(), 2, "{:?}", lessons);
        assert!(lessons.iter().any(|l| l.starts_with("run: ")));
        assert!(areas(&ctx, 12).contains("tools 3"), "{}", areas(&ctx, 12));
        let mut g = crate::memory::shared(&ctx);
        g.note("rules/a", "Never add emojis to code or commit messages.");
        g.note("rules/b", "Never add emojis to code or to commit messages.");
        assert_eq!(standing(&ctx, 300).len(), 1);
        let (text, trail, _) = crate::tools::recall_prompt(&ctx, "edit the file before running", 120);
        assert!(text.starts_with("rules: Never add emojis"), "{}", text);
        assert!(!trail.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_prompt_takes_notes_only_and_the_map_files_are_protected() {
        let (dir, ctx) = crate::graph::tests::filled("mapdb-prompt");
        let (text, trail, _) = crate::tools::recall_prompt(&ctx, "parser owner Anna errors", 200);
        assert!(!text.contains("Anna uses") && !trail.iter().any(|t| t.starts_with("c1-1")), "a log entry has an origin level, a prompt line none: {}", text);
        assert!(lookup_text(&ctx, "parser owner", 100, true).contains("Anna"), "the tool still finds it, with the level of the call");
        for name in ["index.db", "index.db-wal", "index.db-shm"] {
            assert!(crate::protect::is_protected_path(&ctx, &ctx.root.join("memory").join(name)), "{}", name);
        }
        assert!(!crate::protect::is_protected_path(&ctx, &ctx.root.join("memory/notes/rust__errors.md")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_file_is_deleted_and_built_again_and_reindex_reports_what_it_cannot_remove() {
        let (dir, ctx) = crate::graph::tests::filled("mapdb-corrupt");
        assert!(!hits(&ctx, "rust errors", true).is_empty());
        let db = ctx.root.join("memory").join(FILE);
        fs::write(&db, b"this is not a database, not even close, but long enough to look like a header").unwrap();
        let _ = fs::remove_file(ctx.root.join("memory").join("index.db-wal"));
        let _ = fs::remove_file(ctx.root.join("memory").join("index.db-shm"));
        assert!(!hits(&ctx, "rust errors", true).is_empty(), "rebuilt from the notes");
        assert!(reindex(&ctx).unwrap() > 0);
        // a file that cannot be removed is an error, not a message about a rebuilt map
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(ctx.root.join("memory").join(format!("{}{}", FILE, suffix)));
        }
        fs::create_dir(&db).unwrap();
        assert!(reindex(&ctx).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_forgotten_note_leaves_no_text_in_the_database_files() {
        let (dir, ctx) = crate::graph::tests::fixture("mapdb-forget");
        let mut m = Memory::open(&ctx.root);
        m.note("rust/secret", "The vault word is zebrafishxylophone and nobody else may read it.");
        m.note("rust/secret", "Keep the second line.");
        assert!(!hits(&ctx, "zebrafishxylophone", true).is_empty());
        assert!(m.forget("The vault word is zebrafishxylophone and nobody else may read it.").is_some());
        assert!(hits(&ctx, "zebrafishxylophone", true).is_empty());
        for name in ["index.db", "index.db-wal"] {
            let bytes = fs::read(ctx.root.join("memory").join(name)).unwrap_or_default();
            assert!(!bytes.windows(14).any(|w| w == b"zebrafishxylop"), "{} still holds the forgotten text", name);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_rewritten_to_the_same_length_is_read_again_from_its_start() {
        let (dir, ctx) = crate::graph::tests::fixture("mapdb-rewrite");
        let log = ctx.root.join("clusters/c9-1");
        fs::create_dir_all(&log).unwrap();
        let line = |ent: &str| format!("{}\n", serde_json::json!({"t": 1, "C": "c9-1", "L": 1, "text": format!("ENT: {}\nATT: owner\nVAL: Anna", ent)}));
        fs::write(log.join("memory.log"), line("alpha")).unwrap();
        assert_eq!(handles(&hits(&ctx, "alpha owner", true)), vec!["c:c9-1:1".to_string()]);
        fs::write(log.join("memory.log"), line("omega")).unwrap();
        assert!(hits(&ctx, "alpha", true).is_empty(), "the old entry is gone");
        assert_eq!(handles(&hits(&ctx, "omega owner", true)), vec!["c:c9-1:1".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn eight_first_openers_all_get_a_map_and_a_long_query_is_cut() {
        let (dir, ctx) = crate::graph::tests::fixture("mapdb-race");
        Memory::open(&ctx.root).note("rust/errors", "Use anyhow in the binary.");
        let _ = fs::remove_file(ctx.root.join("memory").join(FILE));
        let mem = ctx.root.join("memory");
        let threads: Vec<_> = (0..8).map(|_| { let m = mem.clone(); std::thread::spawn(move || open_synced(&m, None).is_some()) }).collect();
        assert!(threads.into_iter().all(|t| t.join().unwrap()));
        let long = (0..200).map(|i| format!("word{}", i)).collect::<Vec<_>>().join(" ");
        assert!(terms(&long).len() <= MAX_TERMS);
        assert!(terms(&format!("{} anyhow", "x".repeat(600))).iter().all(|t| t.chars().count() <= MAX_QUERY_CHARS));
        assert!(hits(&ctx, &format!("{} anyhow", long), true).len() <= 60);
        let _ = fs::remove_dir_all(&dir);
    }
}
