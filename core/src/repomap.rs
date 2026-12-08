//! The repo map (Ablauf 5): a compact symbol index without tree-sitter.
//!
//! A full tree-sitter index would need a new native dependency per language.
//! Instead the map scans the same definition lines `outline` already finds
//! (functions, types, classes, sections), stores them mtime-cached under
//! `.penelope/index/symbols.json`, and ranks files by import/reference graph:
//! a file that many others import comes first. `repo_map` prints the top of
//! that ranking; the `code` mode summary is one or two kilobytes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::Ctx;

const INDEX_FILE: &str = "index/symbols.json";
const MAX_FILES: usize = 4000;
/// Default interval between background RepoGraph scans in interactive hosts (TUI / Desktop).
pub const DEFAULT_REFRESH_INTERVAL_SECS: u64 = 30;
static REFRESH_LOCK: Mutex<()> = Mutex::new(());

/// A file extension and the marker that opens a definition line, shared with
/// the `outline` tool (`OPENERS` in `files.rs` plus classes and interfaces).
fn opener_for(ext: &str) -> Option<&'static [&'static str]> {
    match ext {
        "rs" => Some(&[
            "fn ", "async fn ", "struct ", "enum ", "trait ", "impl ", "mod ", "type ",
            "pub fn ", "pub async fn ", "pub(crate) fn ", "pub(crate) async fn ",
            "pub struct ", "pub(crate) struct ", "pub enum ", "pub trait ", "pub type ",
        ]),
        "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" => Some(&[
            "function ", "async function ", "class ", "interface ",
            "export function ", "export async function ", "export class ", "export const ", "export interface ",
        ]),
        "py" => Some(&["def ", "async def ", "class "]),
        "go" => Some(&["func ", "type ", "const ", "var "]),
        "md" | "markdown" | "txt" => Some(&["#"]),
        _ => None,
    }
}

fn is_source(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    opener_for(&ext).is_some()
}

/// The symbols of one file: `(line, text)` of every definition line.
fn symbols_of(text: &str, openers: &[&str]) -> Vec<(u64, String)> {
    text.lines().enumerate().filter(|(_, l)| {
        let t = l.trim_start();
        let indent = l.len() - t.len();
        if indent > 8 {
            return false;
        }
        openers.iter().any(|o| t.starts_with(o))
    }).map(|(i, l)| (i as u64 + 1, l.trim_end().chars().take(160).collect())).collect()
}

fn push_ref(out: &mut Vec<String>, s: String) {
    let s = s.trim().trim_matches(|c| matches!(c, '.' | '/' | ':')).to_string();
    if !s.is_empty() && s.len() < 120 && !out.contains(&s) && out.len() < 40 {
        out.push(s);
    }
}

/// The import/reference edges out of one file: module paths from use/mod/import/from/require lines.
fn refs_of(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        let t = line.trim_start_matches(|c| matches!(c, ' ' | '\t'));
        let is_ref_line = t.starts_with("use ")
            || t.starts_with("pub use ")
            || t.starts_with("mod ")
            || t.starts_with("pub mod ")
            || t.starts_with("import ")
            || t.starts_with("from ")
            || t.contains("require(");
        if !is_ref_line {
            continue;
        }
        // Quoted module paths: "crate::x", "./y", "../z", "pkg/file".
        let mut chars = t.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '"' || c == '\'' {
                let mut s = String::new();
                for c in chars.by_ref() {
                    if c == '"' || c == '\'' {
                        break;
                    }
                    s.push(c);
                }
                let clean = s.trim().trim_start_matches(|c| c == '.' || c == '/').to_string();
                if clean.contains('/') || clean.contains("::") || clean.contains('.') {
                    push_ref(&mut out, clean);
                }
            }
        }
        // Bare Rust paths: `use crate::util::helper;` or `mod util;`
        if let Some(rest) = t.strip_prefix("pub use ").or_else(|| t.strip_prefix("use ")) {
            let rest = rest.split(';').next().unwrap_or("").trim().trim_start_matches("crate::").trim_start_matches("super::");
            let bare: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == ':' || *c == '_' || *c == '/').collect();
            let bare = bare.trim_matches(':').to_string();
            if bare.contains("::") || bare.contains('/') {
                push_ref(&mut out, bare);
            }
        } else if let Some(rest) = t.strip_prefix("pub mod ").or_else(|| t.strip_prefix("mod ")) {
            if rest.ends_with(';') {
                let name = rest.trim_end_matches(';').trim();
                if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    push_ref(&mut out, name.to_string());
                }
            }
        } else if let Some(rest) = t.strip_prefix("from ") {
            if let Some(mod_part) = rest.split_whitespace().next() {
                let norm = mod_part.trim_start_matches('.').replace('.', "/");
                if !norm.is_empty() {
                    push_ref(&mut out, norm);
                }
            }
        } else if let Some(rest) = t.strip_prefix("import ") {
            if !rest.starts_with('"') && !rest.starts_with('\'') && !rest.contains(" from ") {
                for item in rest.split(',') {
                    let mod_part = item.split_whitespace().next().unwrap_or("");
                    let norm = mod_part.replace('.', "/");
                    if !norm.is_empty() {
                        push_ref(&mut out, norm);
                    }
                }
            }
        }
        if out.len() >= 40 {
            break;
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
struct FileEntry {
    mtime: u64,
    size: u64,
    symbols: Vec<(u64, String)>,
    refs: Vec<String>,
    refs_cached: bool,
}

/// The cached index: path -> entry.
fn load_index(ctx: &Ctx) -> HashMap<String, FileEntry> {
    let mut out = HashMap::new();
    let Ok(text) = std::fs::read_to_string(ctx.root.join(INDEX_FILE)) else { return out };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return out };
    for (path, e) in v.as_object().map(|o| o.iter().collect::<Vec<_>>()).unwrap_or_default() {
        out.insert(path.clone(), FileEntry {
            mtime: e["mtime"].as_u64().unwrap_or(0),
            size: e["size"].as_u64().unwrap_or(0),
            symbols: e["symbols"].as_array().map(|a| a.iter().filter_map(|s| {
                Some((s["line"].as_u64()?, s["text"].as_str()?.to_string()))
            }).collect()).unwrap_or_default(),
            refs: e["refs"].as_array().map(|a| a.iter().filter_map(|r| r.as_str().map(String::from)).collect()).unwrap_or_default(),
            refs_cached: e.get("refs").is_some(),
        });
    }
    out
}

fn save_index(ctx: &Ctx, index: &HashMap<String, FileEntry>) {
    let mut v = serde_json::Map::new();
    for (path, e) in index {
        v.insert(path.clone(), json!({"mtime": e.mtime, "size": e.size, "refs": e.refs,
            "symbols": e.symbols.iter().map(|(l, t)| json!({"line": l, "text": t})).collect::<Vec<_>>()}));
    }
    let path = ctx.root.join(INDEX_FILE);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = serde_json::to_string(&Value::Object(v)).unwrap_or_default();
    let _ = crate::fslock::write_atomic(&path, body.as_bytes());
}

fn mtime_size(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos().min(u64::MAX as u128) as u64;
    Some((mtime, meta.len()))
}

fn index_entry(path: &Path, mtime: u64, size: u64) -> FileEntry {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let openers = opener_for(&ext).unwrap_or(&[]);
    let text = std::fs::read_to_string(path).unwrap_or_default();
    FileEntry { mtime, size, symbols: symbols_of(&text, openers), refs: refs_of(&text), refs_cached: true }
}

fn root_for(ctx: &Ctx, cwd: &str) -> PathBuf {
    let trimmed = cwd.trim();
    if !trimmed.is_empty() {
        let p = PathBuf::from(trimmed);
        if p.is_dir() {
            return p;
        }
    }
    real_root(ctx)
}

/// Walks the project (skipping dot folders, target, node_modules and the state
/// folder itself) and refreshes the index. Returns `(files, symbols)`.
pub fn refresh(ctx: &Ctx) -> (usize, usize) {
    refresh_in(ctx, "")
}

pub fn refresh_in(ctx: &Ctx, cwd: &str) -> (usize, usize) {
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = root_for(ctx, cwd);
    let mut index = load_index(ctx);
    let before_len = index.len();
    let mut changed = !ctx.root.join(INDEX_FILE).exists();
    let mut seen = HashSet::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let path = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            if path.is_dir() {
                if path == ctx.root {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if !is_source(&path) {
                continue;
            }
            let rel = path.strip_prefix(&root).unwrap_or(&path).display().to_string();
            if seen.len() >= MAX_FILES {
                continue;
            }
            seen.insert(rel.clone());
            let Some((mtime, size)) = mtime_size(&path) else { continue };
            if index.get(&rel).map(|e| e.mtime == mtime && e.size == size && e.refs_cached).unwrap_or(false) {
                continue;
            }
            index.insert(rel, index_entry(&path, mtime, size));
            changed = true;
        }
    }
    index.retain(|k, _| seen.contains(k));
    if index.len() != before_len {
        changed = true;
    }
    let symbols: usize = index.values().map(|e| e.symbols.len()).sum();
    let files = index.len();
    if changed {
        save_index(ctx, &index);
    }
    (files, symbols)
}

/// Incrementally refreshes a single changed or removed source file inside `root_for(ctx, cwd)`.
pub fn refresh_file(ctx: &Ctx, file_path: &Path, cwd: &str) -> bool {
    if !is_source(file_path) {
        return false;
    }
    let root = root_for(ctx, cwd);
    let rel_path = match file_path.strip_prefix(&root) {
        Ok(p) => p.to_path_buf(),
        Err(_) => {
            let Ok(canon_root) = std::fs::canonicalize(&root) else { return false };
            let target = std::fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf());
            let Ok(p) = target.strip_prefix(&canon_root) else { return false };
            p.to_path_buf()
        }
    };
    for comp in rel_path.components() {
        if let std::path::Component::Normal(s) = comp {
            let name = s.to_string_lossy();
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                return false;
            }
        }
    }
    let rel = rel_path.display().to_string();
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut index = load_index(ctx);
    let Some((mtime, size)) = mtime_size(file_path) else {
        if index.remove(&rel).is_some() {
            save_index(ctx, &index);
            return true;
        }
        return false;
    };
    index.insert(rel, index_entry(file_path, mtime, size));
    save_index(ctx, &index);
    true
}

/// Handle returned by `spawn_periodic_refresh` that stops the background RepoGraph thread cleanly on drop.
pub struct RefreshGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Starts a background thread that refreshes the RepoGraph immediately and then on every `interval`.
pub fn spawn_periodic_refresh(ctx: Ctx, cwd: String, interval: Duration) -> RefreshGuard {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = std::thread::Builder::new()
        .name("repomap-periodic".into())
        .spawn(move || {
            let _ = refresh_in(&ctx, &cwd);
            let step = Duration::from_millis(200);
            let mut last = Instant::now();
            while !stop_bg.load(Ordering::SeqCst) {
                std::thread::sleep(step.min(interval));
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                if last.elapsed() >= interval {
                    let _ = refresh_in(&ctx, &cwd);
                    last = Instant::now();
                }
            }
        })
        .ok();
    RefreshGuard { stop, handle }
}

fn real_root(ctx: &Ctx) -> PathBuf {
    if ctx.root.is_absolute() {
        ctx.root.parent().map(PathBuf::from).filter(|p| p.join(".git").exists() || p.join(".penelope").is_dir()).unwrap_or_else(|| ctx.root.clone())
    } else {
        std::env::current_dir().unwrap_or_default()
    }
}

fn rank_from_index(index: &HashMap<String, FileEntry>) -> Vec<(String, usize, usize)> {
    if index.is_empty() {
        return Vec::new();
    }
    let mut hits: HashMap<String, usize> = HashMap::new();
    for (path, entry) in index {
        for r in &entry.refs {
            let norm = r.replace("::", "/");
            let segs: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
            for cand in index.keys() {
                if cand == path {
                    continue;
                }
                let cpath = cand.replace('\\', "/");
                let stem = cpath.rsplit('/').next().unwrap_or(&cpath);
                let stem = stem.split('.').next().unwrap_or(stem);
                if norm == cpath || norm.ends_with(&format!("/{}", cpath)) || segs.iter().any(|s| *s == stem) {
                    *hits.entry(cand.clone()).or_insert(0) += 1;
                }
            }
        }
    }
    let mut rows: Vec<(String, usize, usize)> = index.iter().map(|(p, e)| (p.clone(), *hits.get(p).unwrap_or(&0), e.symbols.len())).collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
    rows
}

/// The ranking: files with symbols, ordered by reference count then symbol count.
pub fn rank(ctx: &Ctx) -> Vec<(String, usize, usize)> {
    rank_from_index(&load_index(ctx))
}

/// The compact repo map: the top files with their symbol counts and first symbols.
pub fn map_text(ctx: &Ctx, limit: usize) -> String {
    map_text_in(ctx, limit, "")
}

pub fn map_text_in(ctx: &Ctx, limit: usize, cwd: &str) -> String {
    let (files, symbols) = refresh_in(ctx, cwd);
    let index = load_index(ctx);
    let rows = rank_from_index(&index);
    if rows.is_empty() {
        return format!("repo map: {} files, {} symbols, no ranked file.", files, symbols);
    }
    let mut out = format!("repo map: {} files, {} symbols\n\n", files, symbols);
    for (path, refs, count) in rows.into_iter().take(limit.max(1).min(60)) {
        out.push_str(&format!("{} ({} symbols, {} refs)\n", path, count, refs));
        if let Some(e) = index.get(&path) {
            for (line, text) in e.symbols.iter().take(8) {
                out.push_str(&format!("  {:>5}  {}\n", line, text.chars().take(100).collect::<String>()));
            }
        }
    }
    out
}

/// Locates matching symbol definitions in the cached code graph and shows 1-hop referencing files.
pub fn locate(ctx: &Ctx, symbol: &str) -> String {
    locate_in(ctx, symbol, "")
}

pub fn locate_in(ctx: &Ctx, symbol: &str, cwd: &str) -> String {
    let needle = symbol.trim();
    if needle.is_empty() {
        return "NOT searched. graph_locate needs a symbol name.".to_string();
    }
    let _ = refresh_in(ctx, cwd);
    let index = load_index(ctx);
    if index.is_empty() {
        return "no source files indexed in code graph.".to_string();
    }
    let mut hits: Vec<(String, u64, String)> = Vec::new();
    for (path, entry) in &index {
        for (line, text) in &entry.symbols {
            if text.contains(needle) {
                hits.push((path.clone(), *line, text.clone()));
            }
        }
    }
    if hits.is_empty() {
        let low = needle.to_lowercase();
        for (path, entry) in &index {
            for (line, text) in &entry.symbols {
                if text.to_lowercase().contains(&low) {
                    hits.push((path.clone(), *line, text.clone()));
                }
            }
        }
    }
    hits.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    if hits.is_empty() {
        return format!("no symbol matching '{}' in code graph ({} indexed files).", needle, index.len());
    }
    let shown: Vec<_> = hits.iter().take(15).cloned().collect();
    let mut out = format!("graph_locate '{}': {} match{} ({} indexed files)\n", needle, hits.len(), if hits.len() == 1 { "" } else { "es" }, index.len());
    for (path, line, text) in &shown {
        out.push_str(&format!("{}:{}  {}\n", path, line, text.chars().take(110).collect::<String>()));
        let cpath = path.replace('\\', "/");
        let stem = cpath.rsplit('/').next().unwrap_or(&cpath).split('.').next().unwrap_or(&cpath);
        let mut refs: Vec<&str> = index.iter()
            .filter(|(other, _)| *other != path)
            .filter(|(_, other_entry)| other_entry.refs.iter().any(|r| {
                let norm = r.replace("::", "/");
                norm == cpath || norm.ends_with(&format!("/{}", cpath)) || norm.split('/').any(|seg| seg == stem)
            }))
            .map(|(other, _)| other.as_str())
            .collect();
        refs.sort();
        refs.truncate(5);
        if !refs.is_empty() {
            out.push_str(&format!("  1-hop refs: {}\n", refs.join(", ")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_finds_definitions_and_ranks_imported_files_first() {
        let dir = std::env::temp_dir().join(format!("penelope-repomap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "mod util;\nuse crate::util::helper;\nfn main() {\n    helper();\n}\n").unwrap();
        std::fs::write(dir.join("src/util.rs"), "pub fn helper() {}\npub struct Config {}\n").unwrap();
        std::fs::write(dir.join("app.py"), "import os\nfrom services.auth import verify_token\ndef serve():\n    pass\nclass App:\n    pass\n").unwrap();
        let py_refs = refs_of(&std::fs::read_to_string(dir.join("app.py")).unwrap());
        assert!(py_refs.contains(&"services/auth".to_string()) && py_refs.contains(&"os".to_string()), "{:?}", py_refs);
        let rs_refs = refs_of(&std::fs::read_to_string(dir.join("src/main.rs")).unwrap());
        assert!(rs_refs.contains(&"util".to_string()), "{:?}", rs_refs);
        let ctx = crate::config::load(&dir.join(".penelope"));
        let (files, symbols) = refresh(&ctx);
        assert_eq!(files, 3, "two Rust files plus one Python file");
        assert!(symbols >= 6, "{}", symbols);
        let rows = rank(&ctx);
        assert!(!rows.is_empty());
        // util.rs is imported by main.rs, so it ranks first among the Rust files.
        let rust: Vec<&str> = rows.iter().filter(|(p, _, _)| p.ends_with(".rs")).map(|(p, _, _)| p.as_str()).collect();
        assert_eq!(rust.first().copied().unwrap_or(""), "src/util.rs", "{:?}", rust);
        let text = map_text(&ctx, 10);
        assert!(text.contains("repo map") && text.contains("src/util.rs") && text.contains("helper"), "{}", text);
        let located = locate(&ctx, "helper");
        assert!(located.contains("src/util.rs:1") && located.contains("1-hop refs: src/main.rs"), "{}", located);
        // Unchanged files are not re-read: the index stays.
        let (files2, symbols2) = refresh(&ctx);
        assert_eq!((files, symbols), (files2, symbols2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_and_crate_visible_symbols_are_indexed() {
        let dir = std::env::temp_dir().join(format!("penelope-repomap-async-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/api.rs"), "pub async fn handle_req() {}\npub(crate) fn check_sig() {}\npub enum Mode { Fast }\n").unwrap();
        std::fs::write(dir.join("worker.py"), "async def poll_queue():\n    pass\n").unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let (files, symbols) = refresh(&ctx);
        assert_eq!(files, 2);
        assert_eq!(symbols, 4);
        assert!(locate(&ctx, "handle_req").contains("src/api.rs:1"));
        assert!(locate(&ctx, "check_sig").contains("src/api.rs:2"));
        assert!(locate(&ctx, "poll_queue").contains("worker.py:1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_file_updates_symbols_immediately_even_within_same_second() {
        let dir = std::env::temp_dir().join(format!("penelope-repomap-inc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let file = dir.join("src/live.rs");
        std::fs::write(&file, "pub fn old_symbol_v1() {}\n").unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        refresh(&ctx);
        assert!(locate(&ctx, "old_symbol_v1").contains("src/live.rs:1"));

        // Wait >= 2ms so ns mtime advances even within the same calendar second, keeping byte length identical.
        std::thread::sleep(Duration::from_millis(5));
        std::fs::write(&file, "pub fn new_symbol_v2() {}\n").unwrap();
        assert!(refresh_file(&ctx, &file, ""));
        assert!(locate(&ctx, "new_symbol_v2").contains("src/live.rs:1"));
        assert!(locate(&ctx, "old_symbol_v1").contains("no symbol matching"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn periodic_refresh_picks_up_new_files_and_stops_cleanly_on_drop() {
        let dir = std::env::temp_dir().join(format!("penelope-repomap-periodic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha_fn() {}\n").unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let guard = spawn_periodic_refresh(ctx.clone(), dir.to_string_lossy().into_owned(), Duration::from_millis(80));
        std::thread::sleep(Duration::from_millis(60));
        std::fs::write(dir.join("src/b.rs"), "pub fn beta_periodic_fn() {}\n").unwrap();
        let mut found = false;
        for _ in 0..25 {
            if locate_in(&ctx, "beta_periodic_fn", &dir.to_string_lossy()).contains("src/b.rs:1") {
                found = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(guard);
        assert!(found, "periodic refresh did not index newly written src/b.rs");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
