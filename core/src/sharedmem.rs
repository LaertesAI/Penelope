//! The shared memory as a folder of Markdown files, and the import of an Obsidian vault into it.
//!
//! The folder is the one `memory::shared_dir` names: the setting `shared_memory.dir` (the person chooses it), else
//! `global_memory`, else `~/.penelope/global-memory`. Next to the waypoint notes of the memory code (folder `notes/`) it may
//! hold ordinary `.md` files that the person writes or that `import_obsidian` copied in. `sync` turns each of them into one
//! waypoint of the shared memory, so the knowledge graph (`graph.rs`) shows them without a second index.
//!
//! * One file is one waypoint. Its id is the path without `.md`, in the clean form of the memory (`obsidian/vault/my-note`).
//! * The lines of the body are the lines of the waypoint. Front-matter tags become a line `Tags: #a #b` and signposts.
//! * `[[wikilinks]]` that name another file of the folder are rewritten to the id of that file, so the graph draws a mention
//!   edge. The file itself stays as it was.
//! * `files-index.json` holds per file the size, the modification time, the SHA-256 of the content and the links. A file whose
//!   size and time did not move is not read. A file whose hash did not move is not written again. Only new, changed and
//!   removed files touch the memory.
//!
//! `sync` runs on the start of a session, before the shared index goes into the prompt, and before a graph is read (after a
//! write the next graph read finds it). No background process runs. Text in these files counts as the person's own (level 3, as
//! every waypoint of the memory); model tools cannot write into the folder (`protect::is_protected_path`), so text of a
//! model or of a web page reaches it only through the person's own act.

use crate::config::Ctx;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// A file larger than this is skipped (1 MB).
pub const MAX_BYTES: u64 = 1_048_576;
const MANIFEST: &str = "files-index.json";
/// The waypoint of a file `a/b.md` is `files/a/b`.
const FILES_PREFIX: &str = "files";
/// `auto_sync` of one folder runs at most once in this time, unless the memory was written in between.
const AUTO_SYNC_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_FILES: usize = 20_000;
const MAX_DEPTH: usize = 16;
const MAX_LINES: usize = 400;
const MAX_LINE_CHARS: usize = 500;
/// Attachments of a vault that the import copies when they are not larger than `MAX_BYTES`.
const ATTACHMENTS: &[&str] = &["png", "jpg", "jpeg", "gif", "svg", "webp", "pdf", "txt", "csv", "mp3", "wav", "m4a", "mp4", "webm"];

/// What one `sync` did. `unchanged` files were not read again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub new: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub skipped: usize,
}

/// What one `import_obsidian` did. The counts are about the notes (`.md`) of the vault.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub new: usize,
    pub changed: usize,
    pub unchanged: usize,
    /// Files that were not taken: a note or attachment over 1 MB, an attachment of a type that is not listed, a link.
    pub skipped: usize,
    /// Small attachments (images, PDF) copied next to the notes so that `![[picture.png]]` still finds its file.
    pub attachments: usize,
    pub dry_run: bool,
    /// The folder the notes went to, `<shared memory>/obsidian/<vault name>`.
    pub target: PathBuf,
    /// What the sync of the shared folder did after the copy. All zero for a dry run.
    pub indexed: SyncReport,
}

impl ImportReport {
    /// One line for the terminal and the desktop.
    pub fn summary(&self) -> String {
        format!("{}{} new, {} changed, {} unchanged, {} skipped ({} attachments copied) -> {}",
                if self.dry_run { "dry run: " } else { "" }, self.new, self.changed, self.unchanged, self.skipped, self.attachments, self.target.display())
    }

    pub fn to_json(&self) -> Value {
        json!({"new": self.new, "changed": self.changed, "unchanged": self.unchanged, "skipped": self.skipped, "attachments": self.attachments,
               "dry_run": self.dry_run, "target": self.target.to_string_lossy(),
               "indexed": {"new": self.indexed.new, "changed": self.indexed.changed, "unchanged": self.indexed.unchanged, "removed": self.indexed.removed}})
    }
}

fn nanos(path: &Path) -> (u64, u64) {
    let m = fs::metadata(path).ok();
    let t = m.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos() as u64).unwrap_or(0);
    (t, m.map(|m| m.len()).unwrap_or(0))
}

/// Every `.md` file under `dir` as (path relative to `dir` with `/`, absolute path), sorted. `skip_top` names a top level
/// folder to leave out. Hidden folders (`.obsidian`, `.trash`, `.git`) and links are never entered. Counts what it leaves out.
fn walk(dir: &Path, skip_top: &[&str], skipped: &mut usize) -> Vec<(String, PathBuf)> {
    walk_limit(dir, skip_top, skipped, MAX_FILES)
}

/// `walk` that stops after `max_visited` directory entries of any kind, files or not, so a folder with millions of
/// other files ends the walk too. The entries left unread count as skipped (one).
fn walk_limit(dir: &Path, skip_top: &[&str], skipped: &mut usize, max_visited: usize) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut visited = 0usize;
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(dir.to_path_buf(), String::new(), 0)];
    'walk: while let Some((d, rel, depth)) = stack.pop() {
        let Ok(read) = fs::read_dir(&d) else { continue };
        for e in read.flatten() {
            visited += 1;
            if visited > max_visited {
                *skipped += 1;
                break 'walk;
            }
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            if name.starts_with('.') {
                continue;
            }
            if ft.is_symlink() {
                *skipped += 1;
                continue;
            }
            let rel_name = if rel.is_empty() { name.clone() } else { format!("{}/{}", rel, name) };
            if ft.is_dir() {
                if depth == 0 && skip_top.contains(&name.as_str()) || depth >= MAX_DEPTH {
                    continue;
                }
                stack.push((e.path(), rel_name, depth + 1));
            } else if ft.is_file() && name.to_lowercase().ends_with(".md") {
                if e.metadata().map(|m| m.len() > MAX_BYTES).unwrap_or(true) {
                    *skipped += 1;
                } else if out.len() < max_visited {
                    out.push((rel_name, e.path()));
                } else {
                    *skipped += 1;
                }
            }
        }
    }
    out.sort();
    out
}

fn without_ext(rel: &str) -> &str {
    rel.strip_suffix(".md").or_else(|| rel.strip_suffix(".MD")).unwrap_or(rel)
}

/// The group a file belongs to for the names of links: a vault under `obsidian/NAME/`, else the whole folder.
fn group_of(rel: &str) -> String {
    let mut parts = rel.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("obsidian"), Some(vault), Some(_)) => format!("obsidian/{}/", vault),
        _ => String::new(),
    }
}

/// Names that a `[[link]]` may use for one file: the path without `.md` and the bare file name, lower case.
struct Names {
    by_path: HashMap<String, String>,
    by_stem: HashMap<String, Vec<String>>,
    ids: HashMap<String, String>,
}

impl Names {
    fn new(rels: &[String]) -> Names {
        let mut ids: HashMap<String, String> = HashMap::new();
        let mut taken: HashMap<String, String> = HashMap::new();
        for rel in rels {
            // a file lives under `files/`, so its waypoint never meets the id of a note (`memory_note`)
            let base = crate::memory::clean_id(&format!("{}/{}", FILES_PREFIX, without_ext(rel)));
            let mut id = base.clone();
            let mut n = 2;
            while taken.contains_key(&id) {
                id = format!("{}-{}", base, n);
                n += 1;
            }
            taken.insert(id.clone(), rel.clone());
            ids.insert(rel.clone(), id);
        }
        let mut by_path = HashMap::new();
        let mut by_stem: HashMap<String, Vec<String>> = HashMap::new();
        for rel in rels {
            let plain = without_ext(rel).to_lowercase();
            by_path.insert(plain.clone(), rel.clone());
            by_stem.entry(plain.rsplit('/').next().unwrap_or("").to_string()).or_default().push(rel.clone());
        }
        Names { by_path, by_stem, ids }
    }

    /// The id of the file that a link in `from` names, or none.
    fn resolve(&self, from: &str, raw: &str) -> Option<String> {
        let target = raw.split('|').next().unwrap_or("").split('#').next().unwrap_or("").trim().replace('\\', "/").to_lowercase();
        let target = target.strip_suffix(".md").unwrap_or(&target).trim_matches('/').to_string();
        if target.is_empty() {
            return None;
        }
        let group = group_of(from);
        let rel = self.by_path.get(&format!("{}{}", group, target)).or_else(|| self.by_path.get(&target)).cloned().or_else(|| {
            let stem = target.rsplit('/').next().unwrap_or("");
            let mut list: Vec<&String> = self.by_stem.get(stem)?.iter().filter(|r| r.starts_with(&group)).collect();
            let here = from.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            list.sort_by_key(|r| (r.rsplit_once('/').map(|(d, _)| d).unwrap_or("") != here, r.len(), (*r).clone()));
            list.first().map(|r| (*r).clone())
        })?;
        self.ids.get(&rel).cloned()
    }
}

fn wiki() -> &'static Regex {
    static R: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| Regex::new(r"\[\[([^\[\]\n]{1,120})\]\]").unwrap())
}

/// The raw targets of the `[[links]]` of a text, embeds (`![[x]]`) left out.
fn raw_links(text: &str) -> Vec<String> {
    wiki().captures_iter(text).filter(|c| {
        let at = c.get(0).map(|m| m.start()).unwrap_or(0);
        at == 0 || text.as_bytes()[at - 1] != b'!'
    }).map(|c| c[1].to_string()).collect()
}

/// Front-matter tags and the text after the front matter.
pub(crate) fn front_matter(text: &str) -> (Vec<String>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")) else { return (Vec::new(), text) };
    let mut offset = 0;
    let mut end = None;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" || line.trim_end() == "..." {
            end = Some(offset + line.len());
            break;
        }
        offset += line.len();
    }
    let Some(end) = end else { return (Vec::new(), text) };
    let head = &rest[..offset];
    let body = &rest[end..];
    let mut tags: Vec<String> = Vec::new();
    let mut in_list = false;
    for line in head.lines() {
        let trimmed = line.trim();
        if in_list {
            if let Some(item) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix('-')) {
                tags.push(item.to_string());
                continue;
            }
            if !trimmed.is_empty() && !line.starts_with(' ') && !line.starts_with('\t') {
                in_list = false;
            } else {
                continue;
            }
        }
        let Some((key, value)) = line.split_once(':') else { continue };
        if !matches!(key.trim().to_lowercase().as_str(), "tags" | "tag") || line.starts_with(' ') {
            continue;
        }
        let value = value.trim().trim_start_matches('[').trim_end_matches(']');
        if value.is_empty() {
            in_list = true;
        } else {
            tags.extend(value.split(|c: char| c == ',' || c.is_whitespace()).map(String::from));
        }
    }
    let mut clean: Vec<String> = Vec::new();
    for t in tags {
        let t = t.trim().trim_matches(|c| c == '"' || c == '\'').trim_start_matches('#').trim().replace(' ', "-");
        if !t.is_empty() && t.chars().count() <= 60 && !clean.contains(&t) {
            clean.push(t);
        }
    }
    (clean, body)
}

/// The lines and signposts one file puts into its waypoint.
fn ingest(ctx: &Ctx, rel: &str, text: &str, names: &Names) -> (Vec<String>, Vec<String>) {
    let (tags, body) = front_matter(text);
    let mut out = String::with_capacity(body.len());
    let mut last = 0;
    for c in wiki().captures_iter(body) {
        let m = c.get(0).unwrap();
        out.push_str(&body[last..m.start()]);
        last = m.end();
        let embed = m.start() > 0 && body.as_bytes()[m.start() - 1] == b'!';
        let alias = c[1].split_once('|').map(|(_, a)| a.trim().to_string()).filter(|a| !a.is_empty());
        match (embed, names.resolve(rel, &c[1])) {
            (false, Some(id)) => out.push_str(&match alias { Some(a) => format!("[[{}|{}]]", id, a), None => format!("[[{}]]", id) }),
            _ => out.push_str(m.as_str()),
        }
    }
    out.push_str(&body[last..]);
    // secrets and, at the level pii, personal data are masked as in every note the person writes
    let masked = crate::tools::guard(ctx, &out);
    let mut lines: Vec<String> = Vec::new();
    if !tags.is_empty() {
        lines.push(format!("Tags: {}", tags.iter().map(|t| format!("#{}", t)).collect::<Vec<_>>().join(" ")));
    }
    for l in masked.lines() {
        let l = l.trim();
        if l.is_empty() {
            continue;
        }
        lines.push(l.chars().take(MAX_LINE_CHARS).collect());
        if lines.len() >= MAX_LINES {
            break;
        }
    }
    let signs: Vec<String> = tags.iter().map(|t| t.to_lowercase()).collect();
    (lines, signs)
}

fn load_manifest(dir: &Path) -> Map<String, Value> {
    fs::read(dir.join(MANIFEST)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v["files"].as_object().cloned()).unwrap_or_default()
}

/// Brings the Markdown files of the shared memory folder into the memory: new and changed files become waypoints, files that
/// are gone lose theirs, files whose content hash did not move are left alone. Does nothing when another process is syncing.
/// Config keys: `shared_memory.dir` (the folder), `global_memory`.
pub fn sync(ctx: &Ctx) -> SyncReport {
    sync_at(ctx, &crate::memory::shared_dir(ctx))
}

/// The store that belongs to a folder of files: the store of the shared memory for its folder, else the folder itself.
fn store_of(ctx: &Ctx, dir: &Path) -> PathBuf {
    if dir == crate::memory::shared_dir(ctx) { crate::memory::shared_store(ctx) } else { dir.to_path_buf() }
}

/// `sync` for the session start, the prompt and the graph: only when the person chose a folder (`shared_memory.dir`) or an
/// import wrote `files-index.json` into the default folder. A person who set nothing sees no change.
pub fn auto_sync(ctx: &Ctx) -> Option<SyncReport> {
    let dir = crate::memory::shared_dir(ctx);
    let store = crate::memory::shared_store(ctx);
    let chosen = ctx.cfg["shared_memory"]["dir"].as_str().map(|d| !d.trim().is_empty()).unwrap_or(false);
    if !(chosen || store.join(MANIFEST).is_file()) {
        return None;
    }
    // Every read of the graph and every prompt calls this: a folder is walked at most once in 30 seconds, and at once
    // when the memory was written since the last walk.
    let now = std::time::Instant::now();
    {
        let mut last = LAST_SYNC.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, gen)) = last.get_or_insert_with(HashMap::new).get(&dir) {
            if now.duration_since(*at) < AUTO_SYNC_EVERY && *gen == WRITES.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
        }
    }
    let report = sync_at(ctx, &dir);
    LAST_SYNC.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new)
        .insert(dir, (std::time::Instant::now(), WRITES.load(std::sync::atomic::Ordering::Relaxed)));
    Some(report)
}

/// When each folder was last synced by `auto_sync`, and the write counter at that time.
static LAST_SYNC: std::sync::Mutex<Option<HashMap<PathBuf, (std::time::Instant, u64)>>> = std::sync::Mutex::new(None);
/// Counts the writes of any memory map (`Memory::save`). A change of the count lets the next `auto_sync` run at once.
static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Called after a memory write.
pub(crate) fn note_write() {
    WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn sync_at(ctx: &Ctx, dir: &Path) -> SyncReport {
    let mut report = SyncReport::default();
    if !dir.is_dir() {
        return report;
    }
    let store = store_of(ctx, dir);
    let _ = fs::create_dir_all(&store);
    let Ok(_lock) = crate::fslock::Lock::take(&store, "sharedmem.lock") else { return report };
    // a store inside the folder keeps its `notes/` out of the walk; a store elsewhere leaves the folder as the person made it
    let files = walk(dir, if store == dir { &["notes"][..] } else { &[][..] }, &mut report.skipped);
    let rels: Vec<String> = files.iter().map(|(r, _)| r.clone()).collect();
    let names = Names::new(&rels);
    let old = load_manifest(&store);
    let mut next = Map::new();
    let mut put: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
    let mut put_rel: Vec<String> = Vec::new();
    for (rel, path) in &files {
        let id = names.ids[rel].clone();
        let (mtime, len) = nanos(path);
        let prev = old.get(rel);
        let prev_links: Vec<String> = prev.and_then(|p| p["links"].as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let sig = |links: &[String]| links.iter().map(|l| names.resolve(rel, l).unwrap_or_default()).collect::<Vec<_>>().join(",");
        if let Some(p) = prev {
            if p["mtime"].as_u64() == Some(mtime) && p["len"].as_u64() == Some(len) && p["id"].as_str() == Some(id.as_str()) && p["sig"].as_str() == Some(sig(&prev_links).as_str()) {
                report.unchanged += 1;
                next.insert(rel.clone(), p.clone());
                continue;
            }
        }
        let Ok(bytes) = fs::read(path) else {
            report.skipped += 1;
            continue;
        };
        let hash = crate::brief::sha256_hex(&bytes);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let links = raw_links(&text);
        let new_sig = sig(&links);
        let same = prev.map(|p| p["hash"].as_str() == Some(hash.as_str()) && p["id"].as_str() == Some(id.as_str()) && p["sig"].as_str() == Some(new_sig.as_str())).unwrap_or(false);
        next.insert(rel.clone(), json!({"mtime": mtime, "len": len, "hash": hash, "id": id, "links": links, "sig": new_sig}));
        if same {
            report.unchanged += 1;
            continue;
        }
        if prev.is_some() { report.changed += 1 } else { report.new += 1 }
        let (lines, signs) = ingest(ctx, rel, &text, &names);
        put.push((id, lines, signs));
        put_rel.push(rel.clone());
    }
    let gone: Vec<String> = old.iter().filter(|(rel, _)| !next.contains_key(*rel) && !rels.contains(rel)).filter_map(|(_, v)| v["id"].as_str().map(String::from)).collect();
    if put.is_empty() && gone.is_empty() && old.len() == next.len() && report.unchanged == next.len() {
        return report;
    }
    let mut memory = crate::memory::Memory::open_at(&store);
    let mut failed = false;
    if !put.is_empty() {
        if let Err(e) = memory.put_waypoints(&put) {
            eprintln!("penelope: NOT synced. {}", e);
            failed = true;
        }
    }
    if !failed && !gone.is_empty() {
        match memory.drop_waypoints(&gone) {
            Ok(_) => report.removed = gone.len(),
            Err(e) => {
                eprintln!("penelope: NOT synced. {}", e);
                failed = true;
            }
        }
    }
    if failed {
        // the files stay unindexed, so the next sync tries them again
        for rel in &put_rel {
            next.remove(rel);
        }
        report.new = 0;
        report.changed = 0;
    }
    let _ = crate::fslock::write_atomic(&store.join(MANIFEST), serde_json::to_string_pretty(&json!({"files": next})).unwrap().as_bytes());
    report
}

fn vault_name(vault: &Path) -> String {
    let raw = vault.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let clean: String = raw.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let clean = clean.trim_matches('-').to_string();
    if clean.is_empty() { "vault".to_string() } else { clean }
}

/// `penelope memory import-obsidian VAULT [--dry-run]`: copies the notes of an Obsidian vault into the shared memory folder
/// under `obsidian/<vault name>/` and indexes them (`sync`). The vault is only read. Skipped: `.obsidian/`, `.trash/` and
/// every other hidden folder, links, notes over 1 MB, attachments over 1 MB or of a type that is not listed. Small
/// attachments are copied unindexed. A second import rewrites the notes whose content differs and reports new, changed,
/// unchanged and skipped. Notes that were deleted in the vault stay in the folder (they may hold edits).
///
/// Config keys: `shared_memory.dir` (the target folder; unset means `~/.penelope/global-memory`). The desktop calls this
/// with the folder the person picked. The notes are the person's own text (level 3): `memory export` shows them only with
/// `--include-person`.
pub fn import_obsidian(ctx: &Ctx, vault: &Path, dry_run: bool) -> Result<ImportReport, String> {
    if !vault.is_dir() {
        return Err(format!("NOT imported. {} is no folder.", vault.display()));
    }
    let shared = crate::memory::shared_dir(ctx);
    let real_vault = crate::files::real_target(vault);
    let real_shared = crate::files::real_target(&shared);
    if real_shared.starts_with(&real_vault) || real_vault.starts_with(&real_shared) {
        return Err("NOT imported. The vault and the shared memory folder lie inside each other. Choose a vault outside the folder (a vault that is the folder itself is indexed already).".to_string());
    }
    let target = shared.join("obsidian").join(vault_name(vault));
    let mut report = ImportReport { dry_run, target: target.clone(), ..Default::default() };
    let mut skipped = 0;
    let notes = walk(vault, &[], &mut skipped);
    report.skipped = skipped;
    for (rel, path) in &notes {
        let bytes = fs::read(path).map_err(|e| format!("NOT imported. Cannot read {}: {}", path.display(), e))?;
        let dest = target.join(rel);
        match fs::read(&dest) {
            Ok(old) if old == bytes => report.unchanged += 1,
            Ok(_) => report.changed += 1,
            Err(_) => report.new += 1,
        }
        if !dry_run && fs::read(&dest).map(|o| o != bytes).unwrap_or(true) {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("NOT imported. Cannot create {}: {}", parent.display(), e))?;
            }
            crate::fslock::write_atomic(&dest, &bytes).map_err(|e| format!("NOT imported. Cannot write {}: {}", dest.display(), e))?;
        }
    }
    // attachments: small files of a listed type, next to the notes
    let mut stack = vec![(vault.to_path_buf(), String::new(), 0usize)];
    while let Some((d, rel, depth)) = stack.pop() {
        let Ok(read) = fs::read_dir(&d) else { continue };
        for e in read.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            if name.starts_with('.') || ft.is_symlink() {
                continue;
            }
            let rel_name = if rel.is_empty() { name.clone() } else { format!("{}/{}", rel, name) };
            if ft.is_dir() {
                if depth < MAX_DEPTH {
                    stack.push((e.path(), rel_name, depth + 1));
                }
                continue;
            }
            let ext = name.rsplit_once('.').map(|(_, x)| x.to_lowercase()).unwrap_or_default();
            if !ft.is_file() || ext == "md" {
                continue;
            }
            let size = e.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
            if size > MAX_BYTES || !ATTACHMENTS.contains(&ext.as_str()) {
                report.skipped += 1;
                continue;
            }
            report.attachments += 1;
            let dest = target.join(&rel_name);
            if !dry_run && fs::metadata(&dest).map(|m| m.len() != size).unwrap_or(true) {
                if let Some(parent) = dest.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::copy(e.path(), &dest);
            }
        }
    }
    if !dry_run {
        report.indexed = sync_at(ctx, &shared);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("penelope-sharedmem-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn ctx_with(tag: &str) -> (Ctx, PathBuf, PathBuf) {
        let base = temp(tag);
        let mut ctx = crate::config::load(&base.join("project").join(".penelope"));
        let shared = base.join("shared");
        ctx.cfg["shared_memory"] = json!({"dir": shared.to_string_lossy()});
        ctx.cfg["_shared_state"] = json!(base.join("state").to_string_lossy());
        (ctx, shared, base)
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn the_shared_folder_is_the_chosen_one_or_today_s() {
        let (ctx, shared, _) = ctx_with("dir");
        assert_eq!(crate::memory::shared_dir(&ctx), shared);
        let mut m = crate::memory::shared(&ctx);
        m.try_note("rules/x", "chosen folder holds this").unwrap();
        assert!(crate::memory::shared_store(&ctx).join("notes").join("rules__x.md").is_file());
        assert!(!shared.join("notes").exists(), "the chosen folder keeps no store");
        let mut plain = crate::config::load(&temp("dir2").join(".penelope"));
        plain.cfg["shared_memory"]["dir"] = json!("");
        plain.cfg["global_memory"] = Value::Null;
        assert_eq!(crate::memory::shared_dir(&plain), crate::memory::global_dir(), "nothing set: today's folder");
        plain.cfg["global_memory"] = json!("/tmp/old-key");
        assert_eq!(crate::memory::shared_dir(&plain), PathBuf::from("/tmp/old-key"), "the older key still works");
        plain.cfg["shared_memory"]["dir"] = json!("/tmp/new-key");
        assert_eq!(crate::memory::shared_dir(&plain), PathBuf::from("/tmp/new-key"), "the new key wins");
    }

    #[test]
    fn a_file_in_the_folder_becomes_a_waypoint_and_a_graph_node_by_hash() {
        let (ctx, shared, _) = ctx_with("sync");
        write(&shared.join("ideas").join("Alpha Plan.md"), "---\ntags: [plan, \"q4\"]\n---\n# Alpha\nWe build the zebra parser. See [[Beta Notes|beta]] and [[Missing]].\n");
        write(&shared.join("ideas").join("Beta Notes.md"), "The beta notes mention nothing.\n");
        let first = sync(&ctx);
        assert_eq!((first.new, first.changed, first.unchanged), (2, 0, 0), "{first:?}");
        let g = crate::graph::Graph::build(&ctx);
        let alpha = g.get("g:files/ideas/alpha-plan").expect("node");
        assert_eq!(alpha.level, 3);
        assert!(alpha.text.contains("Tags: #plan #q4") && alpha.text.contains("zebra parser"), "{}", alpha.text);
        assert!(alpha.text.contains("[[files/ideas/beta-notes|beta]]"), "link rewritten to the id: {}", alpha.text);
        assert!(g.neighbours("g:files/ideas/alpha-plan").iter().any(|n| n.id == "g:files/ideas/beta-notes" && n.outgoing && n.kind == crate::graph::EdgeKind::Mention), "edge from the wikilink");
        // nothing moved: nothing read, nothing written
        let store = crate::memory::shared_store(&ctx);
        let map = fs::read(store.join("map.json")).unwrap();
        let again = sync(&ctx);
        assert_eq!((again.new, again.changed, again.unchanged), (0, 0, 2), "{again:?}");
        assert_eq!(fs::read(store.join("map.json")).unwrap(), map);
        // touch without a change of content: hash says unchanged
        let p = shared.join("ideas").join("Beta Notes.md");
        let body = fs::read_to_string(&p).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&p, &body).unwrap();
        assert_eq!(sync(&ctx).unchanged, 2);
        // a change, a new target for the dead link and a removal
        write(&p, "The beta notes changed about quokka.\n");
        write(&shared.join("ideas").join("Missing.md"), "now it exists\n");
        let third = sync(&ctx);
        assert_eq!((third.new, third.changed), (1, 2), "the file with the link is read again once its target exists: {third:?}");
        let g = crate::graph::Graph::build(&ctx);
        assert!(g.get("g:files/ideas/beta-notes").unwrap().text.contains("quokka"));
        assert!(g.neighbours("g:files/ideas/alpha-plan").iter().any(|n| n.id == "g:files/ideas/missing"));
        fs::remove_file(shared.join("ideas").join("Missing.md")).unwrap();
        let fourth = sync(&ctx);
        assert_eq!(fourth.removed, 1, "{fourth:?}");
        assert!(crate::graph::Graph::build(&ctx).get("g:files/ideas/missing").is_none());
    }

    #[test]
    fn the_cached_graph_follows_a_changed_file_without_a_full_build() {
        let (ctx, shared, _) = ctx_with("cached");
        write(&shared.join("a.md"), "first line about apples\n");
        let g1 = crate::graph::cached(&ctx);
        assert!(g1.get("g:files/a").is_some(), "the graph read synced the folder");
        let before = crate::graph::FULL_BUILDS.lock().unwrap().iter().filter(|p| **p == ctx.root).count();
        drop(g1);
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&shared.join("a.md"), "first line about apples\nsecond line about pears\n");
        // `auto_sync` walks a folder once in 30 seconds; a write of the memory (here: the note counter) lets it walk at once
        note_write();
        let g2 = crate::graph::cached(&ctx);
        assert!(g2.get("g:files/a").unwrap().text.contains("pears"));
        let after = crate::graph::FULL_BUILDS.lock().unwrap().iter().filter(|p| **p == ctx.root).count();
        assert_eq!(before, after, "a changed note is an update of the graph, not a build");
    }

    #[test]
    fn without_a_chosen_folder_a_session_start_scans_nothing() {
        let base = temp("nochoice");
        let mut ctx = crate::config::load(&base.join(".penelope"));
        ctx.cfg["global_memory"] = json!(base.join("global").to_string_lossy());
        ctx.cfg["shared_memory"] = json!({"dir": ""});
        write(&base.join("global").join("stray.md"), "stays where it is\n");
        assert!(auto_sync(&ctx).is_none());
        assert!(!base.join("global").join(MANIFEST).exists());
    }

    fn vault(base: &Path) -> PathBuf {
        let v = base.join("My Vault");
        write(&v.join("Home.md"), "---\ntags:\n  - home\n  - \"#top level\"\n---\nWelcome. Go to [[Projects/Rocket#Plan|the rocket]] and [[Ideas]].\n![[logo.png]]\n");
        write(&v.join("Projects").join("Rocket.md"), "tags: not front matter\nRocket plan, back to [[Home]].\n");
        write(&v.join("Ideas.md"), "---\ntags: wild, green\n---\nIdeas live here.\n");
        write(&v.join("logo.png"), "png-bytes");
        write(&v.join(".obsidian").join("workspace.md"), "must not be read\n");
        write(&v.join(".obsidian").join("app.json"), "{}");
        write(&v.join(".trash").join("Old.md"), "deleted note\n");
        write(&v.join("big.pdf"), &"x".repeat(MAX_BYTES as usize + 1));
        write(&v.join("huge.md"), &"y".repeat(MAX_BYTES as usize + 1));
        write(&v.join("run.sh"), "echo not an attachment\n");
        v
    }

    #[test]
    fn an_obsidian_vault_is_imported_with_links_tags_and_counts() {
        let (ctx, shared, base) = ctx_with("obsidian");
        let v = vault(&base);
        let before: Vec<(PathBuf, Vec<u8>)> = ["Home.md", "Ideas.md", "logo.png", "Projects/Rocket.md"].iter().map(|f| (v.join(f), fs::read(v.join(f)).unwrap())).collect();
        let dry = import_obsidian(&ctx, &v, true).unwrap();
        assert!(dry.dry_run && (dry.new, dry.changed, dry.unchanged) == (3, 0, 0), "{dry:?}");
        assert!(!shared.join("obsidian").exists(), "a dry run writes nothing");
        let r = import_obsidian(&ctx, &v, false).unwrap();
        assert_eq!((r.new, r.changed, r.unchanged, r.skipped, r.attachments), (3, 0, 0, 3, 1), "{r:?}");
        assert_eq!(r.target, shared.join("obsidian").join("My-Vault"));
        assert_eq!(r.indexed.new, 3, "{:?}", r.indexed);
        assert!(r.target.join("logo.png").is_file() && !r.target.join("run.sh").exists() && !r.target.join("big.pdf").exists() && !r.target.join("huge.md").exists());
        assert!(!r.target.join(".obsidian").exists() && !r.target.join(".trash").exists());
        for (p, bytes) in before { assert_eq!(fs::read(&p).unwrap(), bytes, "the vault is not touched: {}", p.display()); }
        assert!(!v.join("files-index.json").exists());
        let g = crate::graph::Graph::build(&ctx);
        let home = g.get("g:files/obsidian/my-vault/home").expect("home");
        assert!(home.text.contains("Tags: #home #top-level"), "{}", home.text);
        let to = |from: &str, to: &str| g.neighbours(from).iter().any(|n| n.id == to && n.outgoing && n.kind == crate::graph::EdgeKind::Mention);
        assert!(to("g:files/obsidian/my-vault/home", "g:files/obsidian/my-vault/projects/rocket"), "path link with heading and alias");
        assert!(to("g:files/obsidian/my-vault/home", "g:files/obsidian/my-vault/ideas"));
        assert!(to("g:files/obsidian/my-vault/projects/rocket", "g:files/obsidian/my-vault/home"));
        assert!(g.get("g:files/obsidian/my-vault/projects/rocket").unwrap().text.contains("tags: not front matter"), "no front matter, no tags");
        // level 3: the export hides them without the flag
        assert!(g.without_person().get("g:files/obsidian/my-vault/home").is_none());
        // a second import: the same counts as unchanged, then one edit
        let same = import_obsidian(&ctx, &v, false).unwrap();
        assert_eq!((same.new, same.changed, same.unchanged), (0, 0, 3), "{same:?}");
        assert_eq!((same.indexed.new, same.indexed.changed), (0, 0));
        write(&v.join("Ideas.md"), "---\ntags: wild\n---\nIdeas live somewhere else now.\n");
        write(&v.join("Fresh.md"), "A new note.\n");
        let third = import_obsidian(&ctx, &v, false).unwrap();
        assert_eq!((third.new, third.changed, third.unchanged), (1, 1, 2), "{third:?}");
        assert_eq!((third.indexed.new, third.indexed.changed), (1, 1));
        assert!(crate::graph::Graph::build(&ctx).get("g:files/obsidian/my-vault/ideas").unwrap().text.contains("somewhere else"));
    }

    #[test]
    fn a_vault_inside_the_shared_folder_is_refused() {
        let (ctx, shared, _) = ctx_with("overlap");
        write(&shared.join("v").join("a.md"), "x\n");
        assert!(import_obsidian(&ctx, &shared.join("v"), false).unwrap_err().contains("inside each other"));
        assert!(import_obsidian(&ctx, &shared.join("nope"), false).is_err());
    }

    #[test]
    fn front_matter_tags_take_every_yaml_form() {
        assert_eq!(front_matter("---\ntags: [a, b]\n---\nbody").0, vec!["a", "b"]);
        assert_eq!(front_matter("---\ntags: a, #b c\n---\nbody").0, vec!["a", "b", "c"]);
        assert_eq!(front_matter("---\ntitle: x\ntags:\n  - one\n  - two words\nother: y\n---\nbody").0, vec!["one", "two-words"]);
        assert_eq!(front_matter("---\ntags: a\n---\nbody").1, "body");
        assert!(front_matter("no front matter\ntags: a").0.is_empty());
        assert!(front_matter("---\ntags: a\nnever closed").0.is_empty());
    }
    #[test]
    fn a_model_cannot_write_into_the_chosen_folder() {
        let (ctx, shared, _) = ctx_with("protect");
        let _ = fs::create_dir_all(&shared);
        assert!(crate::protect::is_protected_path(&ctx, &shared.join("obsidian").join("v").join("x.md")), "text written there would become a level 3 note");
        assert!(crate::protect::path_refusal(&ctx, &shared.join("a.md")).is_some());
        let mut plain = ctx.clone();
        plain.cfg["shared_memory"]["dir"] = json!("");
        assert!(!crate::protect::is_protected_path(&plain, &shared.join("a.md")), "nothing chosen: no new rule");
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
        v.sort();
        v
    }

    #[test]
    fn the_chosen_folder_holds_only_the_persons_files() {
        let (ctx, shared, _) = ctx_with("clean");
        write(&shared.join("a.md"), "apples\n");
        write(&shared.join("sub").join("b.md"), "pears\n");
        sync(&ctx);
        crate::memory::shared(&ctx).try_note("rules/x", "a note of the memory").unwrap();
        let mut list = names_in(&shared);
        list.retain(|n| n != "a.md" && n != "sub");
        assert!(list.is_empty(), "index files in the person's folder: {:?}", list);
        let store = crate::memory::shared_store(&ctx);
        assert!(store != shared && store.starts_with(ctx.cfg["_shared_state"].as_str().unwrap()), "{}", store.display());
        for f in ["map.json", MANIFEST, "notes"] {
            assert!(store.join(f).exists(), "{} in the store", f);
        }
        // nothing chosen: the store is the folder, as before
        let mut plain = ctx.clone();
        plain.cfg["shared_memory"]["dir"] = json!("");
        assert_eq!(crate::memory::shared_store(&plain), crate::memory::shared_dir(&plain));
    }

    #[test]
    fn a_file_waypoint_never_meets_a_note_and_a_deleted_file_drops_only_its_own() {
        let (ctx, shared, _) = ctx_with("namespace");
        crate::memory::shared(&ctx).try_note("ideas/alpha-plan", "the note about alpha").unwrap();
        write(&shared.join("ideas").join("Alpha Plan.md"), "the file about alpha\n");
        sync(&ctx);
        let g = crate::graph::Graph::build(&ctx);
        let note = g.get("g:ideas/alpha-plan").expect("the note keeps its id");
        assert!(note.text.contains("the note about alpha") && !note.text.contains("the file about alpha"), "{}", note.text);
        assert!(g.get("g:files/ideas/alpha-plan").unwrap().text.contains("the file about alpha"));
        fs::remove_file(shared.join("ideas").join("Alpha Plan.md")).unwrap();
        let r = sync(&ctx);
        assert_eq!(r.removed, 1, "{r:?}");
        let g = crate::graph::Graph::build(&ctx);
        assert!(g.get("g:files/ideas/alpha-plan").is_none());
        assert!(g.get("g:ideas/alpha-plan").unwrap().text.contains("the note about alpha"), "the note is still there");
    }

    #[test]
    fn a_walk_stops_at_the_limit_of_visited_entries_and_enters_no_linked_folder() {
        let base = temp("walk");
        for n in 0..30 {
            write(&base.join(format!("other-{}.txt", n)), "x");
        }
        write(&base.join("a.md"), "x");
        let mut skipped = 0;
        let found = walk_limit(&base, &[], &mut skipped, 10);
        assert!(found.len() <= 1 && skipped >= 1, "the walk went on past 10 entries: {} found, {} skipped", found.len(), skipped);
        let mut skipped = 0;
        assert_eq!(walk_limit(&base, &[], &mut skipped, 100).len(), 1);
        assert_eq!(skipped, 0);
        #[cfg(unix)]
        {
            let outside = temp("walk-outside");
            write(&outside.join("secret.md"), "outside\n");
            let inside = temp("walk-link");
            std::os::unix::fs::symlink(&outside, inside.join("linked")).unwrap();
            write(&inside.join("own.md"), "own\n");
            let mut skipped = 0;
            let found = walk(&inside, &[], &mut skipped);
            assert_eq!(found.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>(), vec!["own.md"]);
            assert_eq!(skipped, 1);
        }
    }

    #[test]
    fn auto_sync_walks_a_folder_once_in_30_seconds_unless_the_memory_was_written() {
        let (ctx, shared, _) = ctx_with("rate");
        write(&shared.join("a.md"), "first\n");
        assert_eq!(auto_sync(&ctx).map(|r| r.new), Some(1));
        write(&shared.join("b.md"), "second\n");
        // The write counter belongs to the process, so a test beside this one can let a call walk: one that waits is enough.
        let waits = || (0..50).any(|_| auto_sync(&ctx).is_none());
        assert!(auto_sync(&ctx).is_none(), "the second call within 30 seconds walks nothing");
        crate::memory::shared(&ctx).try_note("rules/y", "a write of the memory").unwrap();
        let after = auto_sync(&ctx).expect("a memory write lets the next call walk");
        assert_eq!(after.new, 1, "{after:?}");
        assert!(waits(), "and then it waits again");
        // `sync` itself is never held back
        assert_eq!(sync(&ctx).unchanged, 2);
    }

    #[test]
    fn a_command_that_writes_into_the_chosen_folder_is_refused_like_a_write() {
        let (ctx, shared, _) = ctx_with("command");
        let _ = fs::create_dir_all(&shared);
        let cmd = format!("echo injected > {}/rule.md", shared.display());
        assert!(crate::protect::command_refusal(&ctx, &cmd).is_some(), "{}", cmd);
        let cmd = format!("cp x.md {}", crate::memory::shared_store(&ctx).display());
        assert!(crate::protect::command_refusal(&ctx, &cmd).is_some(), "the store too: {}", cmd);
        assert!(crate::protect::command_refusal(&ctx, "echo hello > out.txt").is_none());
        let mut plain = ctx.clone();
        plain.cfg["shared_memory"]["dir"] = json!("");
        assert!(crate::protect::command_refusal(&plain, &format!("echo x > {}/rule.md", shared.display())).is_none(), "nothing chosen: no new rule");
    }

    #[test]
    fn the_import_report_has_the_json_shape_the_desktop_parses() {
        let report = ImportReport { new: 3, changed: 1, unchanged: 2, skipped: 4, attachments: 5, dry_run: false, target: PathBuf::from("/x/obsidian/V"),
                                    indexed: SyncReport { new: 3, changed: 1, unchanged: 0, removed: 0, skipped: 0 } };
        let v = report.to_json();
        assert_eq!(v, json!({"new": 3, "changed": 1, "unchanged": 2, "skipped": 4, "attachments": 5, "dry_run": false, "target": "/x/obsidian/V",
                             "indexed": {"new": 3, "changed": 1, "unchanged": 0, "removed": 0}}));
    }
}
