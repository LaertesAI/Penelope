//! Search over the stored conversations with an inverted index.
//!
//! The index is one file, `.penelope/session-index.json`: for every word the sessions that contain it with the
//! number of times, and for every session its length in words and the stamp of its transcript. Only what the person
//! said and what Penelope answered is indexed (the transcript items `user` and `reply`); tool calls, tool results,
//! notes and errors are not. A search ranks sessions with the BM25 of `toolsearch.rs`.
//!
//! The index follows the transcripts: `sessions::save_transcript` calls `update` after each recorded turn, which
//! replaces the postings of that one session. A search first compares the stamp of every transcript with the stamp
//! in the index and indexes the sessions that differ, so a transcript that another process wrote is found as well.
//!
//! The text of a session is what the person typed and what the model answered, so it keeps the level of the notes of
//! the person (level 3, see `mitos.rs`). `memory_find` lists sessions only where it lists level 3 notes: the built-in
//! tool and the Kerkis server started with `--allow-person`. Without the flag no session is listed, not even a title.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;

/// The origin level of the text of a session: the same as the notes of the person.
pub const LEVEL: u8 = 3;
const INDEXED_KINDS: &[&str] = &["user", "reply"];

fn path(ctx: &Ctx) -> PathBuf {
    ctx.root.join("session-index.json")
}

/// The words of the index: `toolsearch::tokens`, without its stop words.
fn words(text: &str) -> Vec<String> {
    crate::toolsearch::tokens(text)
}

/// The text of the items that are indexed, one string per item.
fn texts(items: &[Value]) -> Vec<String> {
    items.iter().filter(|i| INDEXED_KINDS.contains(&i["k"].as_str().unwrap_or("")))
        .filter_map(|i| i["t"].as_str().map(str::to_string)).filter(|t| !t.trim().is_empty()).collect()
}

#[derive(Default)]
struct Index {
    /// word -> session id -> times
    postings: BTreeMap<String, BTreeMap<String, u32>>,
    /// session id -> (length in words, transcript stamp, the words it has)
    docs: BTreeMap<String, (u32, String, Vec<String>)>,
}

impl Index {
    fn load(ctx: &Ctx) -> Index {
        let Some(v) = fs::read_to_string(path(ctx)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { return Index::default() };
        if v["v"].as_u64() != Some(1) { return Index::default(); }
        let mut ix = Index::default();
        for (id, d) in v["docs"].as_object().into_iter().flatten() {
            ix.docs.insert(id.clone(), (d["len"].as_u64().unwrap_or(0) as u32, d["stamp"].as_str().unwrap_or("").to_string(),
                                       d["terms"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()));
        }
        for (w, m) in v["postings"].as_object().into_iter().flatten() {
            let row: BTreeMap<String, u32> = m.as_object().into_iter().flatten().filter_map(|(id, n)| Some((id.clone(), n.as_u64()? as u32))).collect();
            if !row.is_empty() { ix.postings.insert(w.clone(), row); }
        }
        ix
    }

    fn save(&self, ctx: &Ctx) {
        let docs: serde_json::Map<String, Value> = self.docs.iter().map(|(id, (len, stamp, terms))| (id.clone(), json!({"len": len, "stamp": stamp, "terms": terms}))).collect();
        let postings: serde_json::Map<String, Value> = self.postings.iter().map(|(w, m)| (w.clone(), json!(m))).collect();
        let _ = fs::create_dir_all(&ctx.root);
        let _ = crate::fslock::write_atomic(&path(ctx), json!({"v": 1, "docs": docs, "postings": postings}).to_string().as_bytes());
    }

    fn remove(&mut self, id: &str) {
        if let Some((_, _, terms)) = self.docs.remove(id) {
            for w in terms {
                if let Some(m) = self.postings.get_mut(&w) {
                    m.remove(id);
                    if m.is_empty() { self.postings.remove(&w); }
                }
            }
        }
    }

    fn put(&mut self, id: &str, stamp: &str, items: &[Value]) {
        self.remove(id);
        let mut counts: HashMap<String, u32> = HashMap::new();
        let mut len = 0u32;
        for t in texts(items) {
            for w in words(&t) { *counts.entry(w).or_insert(0) += 1; len += 1; }
        }
        let mut terms: Vec<String> = counts.keys().cloned().collect();
        terms.sort();
        for (w, n) in counts { self.postings.entry(w).or_default().insert(id.to_string(), n); }
        self.docs.insert(id.to_string(), (len, stamp.to_string(), terms));
    }
}

/// A stamp that changes when the transcript file changes: its size and modification time.
fn stamp_of(ctx: &Ctx, id: &str) -> String {
    let name: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    let Ok(meta) = fs::metadata(ctx.root.join("sessions").join(format!("{}.json", name))) else { return String::new() };
    let t = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{}", meta.len(), t)
}

fn locked<T>(ctx: &Ctx, f: impl FnOnce() -> T) -> Option<T> {
    let _ = fs::create_dir_all(&ctx.root);
    let _lock = crate::fslock::Lock::take(&ctx.root, "session-index.lock").ok()?;
    Some(f())
}

/// Replaces the postings of one session with its transcript `items`. Called after each recorded turn.
pub fn update(ctx: &Ctx, id: &str, items: &[Value]) {
    locked(ctx, || {
        let mut ix = Index::load(ctx);
        ix.put(id, &stamp_of(ctx, id), items);
        ix.save(ctx);
    });
}

/// Takes a session out of the index (the session was deleted).
pub fn remove(ctx: &Ctx, id: &str) {
    locked(ctx, || {
        let mut ix = Index::load(ctx);
        if ix.docs.contains_key(id) {
            ix.remove(id);
            ix.save(ctx);
        }
    });
}

/// Brings the index in line with the sessions: new or changed transcripts are indexed, deleted sessions are dropped.
/// Returns the number of sessions it had to index again.
pub fn sync(ctx: &Ctx) -> usize {
    locked(ctx, || {
        let mut ix = Index::load(ctx);
        let ids: Vec<String> = crate::sessions::all(ctx).iter().filter_map(|s| s["id"].as_str().map(str::to_string)).collect();
        let mut changed = 0;
        for id in &ids {
            let stamp = stamp_of(ctx, id);
            if stamp.is_empty() { continue; }
            if ix.docs.get(id).map(|d| d.1 != stamp).unwrap_or(true) {
                ix.put(id, &stamp, &crate::sessions::load_transcript(ctx, id));
                changed += 1;
            }
        }
        let gone: Vec<String> = ix.docs.keys().filter(|k| !ids.contains(k)).cloned().collect();
        for id in &gone { ix.remove(id); }
        if changed > 0 || !gone.is_empty() { ix.save(ctx); }
        changed
    }).unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub id: String,
    pub title: String,
    pub score: f64,
    /// The lines of the transcript that hold most query words, best first, at most 2.
    pub lines: Vec<String>,
}

/// The sessions that match `query`, best first. A session needs at least half of the query words (rounded up).
pub fn search(ctx: &Ctx, query: &str, limit: usize) -> Vec<Hit> {
    let mut q = words(query);
    q.sort();
    q.dedup();
    if q.is_empty() { return Vec::new(); }
    sync(ctx);
    let ix = Index::load(ctx);
    let n = ix.docs.len() as f64;
    if n == 0.0 { return Vec::new(); }
    let avg = (ix.docs.values().map(|d| d.0 as f64).sum::<f64>() / n).max(1.0);
    let mut score: HashMap<&str, (f64, usize)> = HashMap::new();
    for w in &q {
        let Some(row) = ix.postings.get(w) else { continue };
        let df = row.len() as f64;
        for (id, tf) in row {
            let len = ix.docs.get(id).map(|d| d.0 as f64).unwrap_or(avg);
            let e = score.entry(id.as_str()).or_insert((0.0, 0));
            e.0 += crate::toolsearch::bm25_term(n, df, *tf as f64, len, avg);
            e.1 += 1;
        }
    }
    let need = q.len().div_ceil(2);
    let mut ranked: Vec<(&str, f64)> = score.into_iter().filter(|(_, (_, m))| *m >= need).map(|(id, (s, _))| (id, s)).collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0.cmp(b.0)));
    let sessions = crate::sessions::all(ctx);
    ranked.into_iter().take(limit.clamp(1, 20)).map(|(id, s)| {
        let title = sessions.iter().find(|e| e["id"].as_str() == Some(id)).and_then(|e| e["title"].as_str()).unwrap_or("").to_string();
        Hit { id: id.to_string(), title, score: (s * 100.0).round() / 100.0, lines: matching_lines(ctx, id, &q) }
    }).collect()
}

/// The two lines of the transcript with the most query words.
fn matching_lines(ctx: &Ctx, id: &str, q: &[String]) -> Vec<String> {
    let mut scored: Vec<(usize, String)> = Vec::new();
    for t in texts(&crate::sessions::load_transcript(ctx, id)) {
        for line in t.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let have = words(line);
            let hits = q.iter().filter(|w| have.contains(w)).count();
            if hits > 0 { scored.push((hits, line.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect())); }
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.dedup_by(|a, b| a.1 == b.1);
    scored.into_iter().take(2).map(|(_, l)| l).collect()
}

/// The result as text for `penelope sessions search`: one block per session with its id, title and matching lines.
pub fn text(ctx: &Ctx, query: &str, limit: usize) -> String {
    if words(query).is_empty() {
        return "give the words to look for, for example: penelope sessions search flaky parser test\n".to_string();
    }
    let hits = search(ctx, query, limit);
    if hits.is_empty() { return format!("no stored conversation matches \"{}\"\n", query.trim()); }
    let mut out = String::new();
    for (i, h) in hits.iter().enumerate() {
        out.push_str(&format!("{}. {} · {} · bm25 {:.2}\n", i + 1, h.id, h.title, h.score));
        for l in &h.lines { out.push_str(&format!("     ...{}\n", l)); }
    }
    out
}

/// The sessions as pointers for `memory_find`, in its line format. `lines` false leaves the matching text out. Returns the lines and the highest level among them (0 when there are none).
pub fn pointer_lines(ctx: &Ctx, query: &str, limit: usize, lines: bool, start: usize) -> (Vec<String>, u8) {
    let hits = search(ctx, query, limit);
    let level = if hits.is_empty() { 0 } else { LEVEL };
    let rows = hits.iter().enumerate().map(|(i, h)| {
        let line = if lines { h.lines.first().cloned().unwrap_or_default() } else { String::new() };
        format!("{}. s:{} · {} · \"{}\" · sessions/{}.json · L{} sessions · score {:.2} · read: session_search \"{}\"", start + i + 1, h.id,
                h.title, line, h.id, LEVEL, h.score, h.title.chars().take(40).collect::<String>().replace('"', ""))
    }).collect();
    (rows, level)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str) -> Ctx {
        let dir = std::env::temp_dir().join(format!("penelope-sessindex-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".penelope")).unwrap();
        crate::config::load(&dir.join(".penelope"))
    }

    fn session(ctx: &Ctx, id: &str, title: &str, items: Vec<Value>) {
        crate::sessions::record(ctx, id, title, 1, (1, 1)).unwrap();
        crate::sessions::save_transcript(ctx, id, &items);
    }

    fn talk(user: &str, reply: &str) -> Vec<Value> {
        vec![json!({"k": "user", "t": user}), json!({"k": "tool", "name": "read", "detail": "zebrafish.rs", "summary": "zebrafish secret in a tool result"}),
             json!({"k": "reply", "t": reply})]
    }

    #[test]
    fn saving_a_transcript_updates_the_index_and_a_search_finds_the_session_with_its_lines() {
        let c = ctx("basic");
        session(&c, "s1", "flaky parser test", talk("Please fix the flaky parser test.", "The test sleeps 50 ms; I made it wait for the lock instead.\nDone."));
        session(&c, "s2", "release notes", talk("Write the release notes for 0.12.", "Here are the notes."));
        assert!(path(&c).is_file(), "the index file exists after the first recorded turn");
        let hits = search(&c, "flaky parser", 5);
        assert_eq!(hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), vec!["s1"]);
        assert_eq!(hits[0].title, "flaky parser test");
        assert!(hits[0].lines[0].contains("flaky parser test"), "{:?}", hits[0].lines);
        assert!(text(&c, "release notes", 5).contains("s2 · release notes"));
        assert!(text(&c, "nothing like it zzz", 5).contains("no stored conversation"));
        assert!(text(&c, "the and", 5).contains("give the words"));
    }

    #[test]
    fn tool_results_and_notes_are_not_indexed() {
        let c = ctx("tools");
        session(&c, "s1", "t", talk("hello there", "hi"));
        assert!(search(&c, "zebrafish", 5).is_empty());
        let ix = Index::load(&c);
        assert!(!ix.postings.contains_key("zebrafish") && ix.postings.contains_key("hello"));
    }

    #[test]
    fn bm25_ranks_the_session_with_more_and_rarer_words_first() {
        let c = ctx("rank");
        session(&c, "a", "a", talk("deploy the staging server", "ok"));
        session(&c, "b", "b", talk("deploy deploy deploy staging staging", "deploy again, staging is down"));
        session(&c, "c", "c", talk("the staging cluster is fine", "yes"));
        for i in 0..6 { session(&c, &format!("f{}", i), "f", talk("unrelated chatter about lunch", "tasty")); }
        let ids: Vec<String> = search(&c, "deploy staging", 5).into_iter().map(|h| h.id).collect();
        assert_eq!(ids[0], "b");
        assert!(ids.contains(&"a".to_string()));
        let pos = |id: &str| ids.iter().position(|x| x == id);
        assert!(pos("c").is_none() || pos("c") > pos("a"), "a session with one of two words ranks below one with both: {:?}", ids);
    }

    #[test]
    fn a_changed_transcript_is_indexed_again_and_a_deleted_session_leaves_the_index() {
        let c = ctx("sync");
        session(&c, "s1", "one", talk("alpha topic", "beta"));
        assert_eq!(search(&c, "gamma", 5).len(), 0);
        // another process rewrites the transcript without calling update
        fs::write(c.root.join("sessions/s1.json"), serde_json::to_string(&talk("gamma topic now", "delta")).unwrap()).unwrap();
        assert_eq!(search(&c, "gamma", 5).len(), 1, "the stamp changed, so the search indexed it again");
        assert_eq!(search(&c, "alpha", 5).len(), 0, "the old words are gone");
        assert!(crate::sessions::delete(&c, "s1"));
        assert!(search(&c, "gamma", 5).is_empty());
        assert!(!Index::load(&c).docs.contains_key("s1"));
    }

    #[test]
    fn the_index_is_incremental_only_the_changed_session_is_read_again() {
        let c = ctx("incr");
        session(&c, "s1", "one", talk("first topic", "r1"));
        session(&c, "s2", "two", talk("second topic", "r2"));
        assert_eq!(sync(&c), 0, "both were indexed when saved");
        crate::sessions::save_transcript(&c, "s2", &talk("second topic changed", "r2"));
        assert_eq!(sync(&c), 0, "save_transcript updated the index itself");
        fs::write(c.root.join("sessions/s2.json"), serde_json::to_string(&talk("third topic", "r")).unwrap()).unwrap();
        assert_eq!(sync(&c), 1);
        assert_eq!(sync(&c), 0);
    }

    #[test]
    fn a_broken_index_file_is_rebuilt_from_the_transcripts() {
        let c = ctx("broken");
        session(&c, "s1", "one", talk("lantern festival plans", "ok"));
        fs::write(path(&c), "{not json").unwrap();
        assert_eq!(search(&c, "lantern", 5).len(), 1);
    }

    #[test]
    fn memory_find_text_lists_a_session_after_the_notes_and_never_says_unknown_when_a_session_matches() {
        let c = ctx("findtext");
        session(&c, "s1", "harbour licence", talk("How do I renew the zeppelin licence?", "Send form Z-9."));
        crate::memory::Memory::open(&c.root).note("harbour/forms", "The harbour office takes form Z-9.");
        let said = crate::graph::find_text(&c, "zeppelin licence", 5);
        assert!(said.contains("s:s1 · harbour licence · \"How do I renew the zeppelin licence?\" · sessions/s1.json · L3 sessions"), "{}", said);
        assert!(!said.starts_with("unknown"), "{}", said);
        let both = crate::graph::find_text(&c, "form", 5);
        let lines: Vec<&str> = both.lines().collect();
        assert!(lines[0].contains("p:harbour/forms") && lines.last().unwrap().contains("s:s1"), "{}", both);
        assert!(crate::graph::find_text(&c, "quantum chromodynamics", 5).starts_with("unknown"));
    }

    #[test]
    fn the_pointer_lines_show_the_matching_text_only_with_the_person_flag() {
        let c = ctx("pointer");
        session(&c, "s1", "tax questions", talk("What is the deadline for my tax return?", "The deadline is 31 July."));
        let (full, level) = pointer_lines(&c, "tax deadline", 5, true, 0);
        assert_eq!(level, 3);
        assert!(full[0].starts_with("1. s:s1 · tax questions · \"What is the deadline for my tax return?\""), "{}", full[0]);
        assert!(full[0].contains("L3 sessions") && full[0].contains("read: session_search"));
        let (title_only, _) = pointer_lines(&c, "tax deadline", 5, false, 2);
        assert!(title_only[0].starts_with("3. s:s1 · tax questions · \"\" ·"), "{}", title_only[0]);
        assert!(!title_only[0].contains("31 July") && !title_only[0].contains("deadline for my tax"));
        assert_eq!(pointer_lines(&c, "unrelated", 5, true, 0), (Vec::new(), 0));
    }
}
