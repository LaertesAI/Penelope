//! A process cache for the `memory.log` files of the clusters, for `mcpmem.rs`.
//!
//! `memory_search` used to read every log again on every call and match each word against every entry. This module
//! keeps the parsed entries of all logs in memory, reads only the bytes that were appended since the last call, and
//! answers with an inverted word index. The answer is the one the full scan gave: a word matches when it is a
//! substring of the lowercased text, so a query word is looked up in every vocabulary token that contains it, and the
//! posting lists of those tokens are joined. Entries are split at whitespace only, so a word without whitespace never
//! spans two tokens.
//!
//! A log that became shorter, or whose bytes before the read offset changed, or a cluster folder that vanished,
//! makes the cache start again from the files. A log is append-only, so nothing else changes under it.

use crate::config::Ctx;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// How many bytes before the read offset are compared to notice a log that was replaced.
const TAIL_CHECK: usize = 32;

/// One entry of a log, as `mcpmem` shows it.
#[derive(Clone, Debug)]
pub struct Rec {
    pub cluster: String,
    pub t: u64,
    pub level: u8,
    /// Line of the log, counted from 1 over every line, readable or not.
    pub line: usize,
    pub text: String,
}

/// The answer of `search`.
pub struct Found {
    /// `all-words` or `ranked`.
    pub mode: &'static str,
    pub total: usize,
    pub hits: Vec<Rec>,
}

struct Entry {
    cluster: u32,
    t: u64,
    level: u8,
    line: u32,
    text: String,
}

struct Cluster {
    name: String,
    path: PathBuf,
    offset: u64,
    tail: Vec<u8>,
    /// Lines read so far, readable or not.
    lines: u32,
    /// The last line was valid and had no newline yet: it counts as read, and the next byte must close it.
    open: bool,
    /// Entries per origin level.
    per_level: [usize; 4],
    stamp: Option<(u64, i128)>,
}

#[derive(Default)]
struct LogIndex {
    clusters: Vec<Cluster>,
    by_name: HashMap<String, usize>,
    entries: Vec<Entry>,
    /// Lowercase whitespace token to the ascending ids of the entries that hold it.
    postings: HashMap<String, Vec<u32>>,
}

fn caches() -> &'static Mutex<HashMap<PathBuf, LogIndex>> {
    static CACHES: OnceLock<Mutex<HashMap<PathBuf, LogIndex>>> = OnceLock::new();
    CACHES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn clusters_dir(ctx: &Ctx) -> PathBuf {
    ctx.root.join("clusters")
}

fn mtime_ns(m: &fs::Metadata) -> i128 {
    match m.modified().ok().map(|t| t.duration_since(std::time::UNIX_EPOCH)) {
        Some(Ok(d)) => d.as_nanos() as i128,
        Some(Err(e)) => -(e.duration().as_nanos() as i128),
        None => 0,
    }
}

fn parse(line: &[u8]) -> Option<(u64, u8, String)> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let text = String::from_utf8_lossy(line);
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let body = v["text"].as_str()?;
    Some((v["t"].as_u64().unwrap_or(0), v["L"].as_u64().unwrap_or(1).min(3) as u8, body.to_string()))
}

impl LogIndex {
    fn add_entry(&mut self, cluster: usize, line: u32, rec: (u64, u8, String)) {
        let id = self.entries.len() as u32;
        let (t, level, text) = rec;
        let mut seen: HashSet<String> = HashSet::new();
        for tok in text.to_lowercase().split_whitespace() {
            if seen.insert(tok.to_string()) {
                self.postings.entry(tok.to_string()).or_default().push(id);
            }
        }
        self.clusters[cluster].per_level[level as usize] += 1;
        self.entries.push(Entry { cluster: cluster as u32, t, level, line, text });
    }

    /// Reads what was appended to one log. `false` when the log must be read again from the start.
    fn read_cluster(&mut self, c: usize) -> bool {
        let path = self.clusters[c].path.clone();
        let Ok(mut file) = fs::File::open(&path) else { return self.clusters[c].offset == 0 };
        let Ok(meta) = file.metadata() else { return true };
        let (len, mtime) = (meta.len(), mtime_ns(&meta));
        let cl = &self.clusters[c];
        if len < cl.offset {
            return false;
        }
        if cl.stamp == Some((len, mtime)) || (len == cl.offset && !cl.open) {
            return true;
        }
        let keep = cl.tail.len() as u64;
        let start = cl.offset - keep;
        let mut buf = Vec::with_capacity((len - start) as usize);
        if file.seek(SeekFrom::Start(start)).is_err() || file.take(len - start).read_to_end(&mut buf).is_err() {
            return true;
        }
        if buf.len() < keep as usize || buf[..keep as usize] != self.clusters[c].tail[..] {
            return false;
        }
        let mut fresh = &buf[keep as usize..];
        if fresh.is_empty() {
            self.clusters[c].stamp = Some((len, mtime));
            return true;
        }
        let mut consumed = 0usize;
        if self.clusters[c].open {
            // The last readable line had no newline. Appended bytes must start with the one that closes it.
            if fresh[0] != b'\n' {
                return false;
            }
            fresh = &fresh[1..];
            consumed = 1;
            self.clusters[c].open = false;
        }
        let mut line_no = self.clusters[c].lines;
        let mut pos = 0usize;
        while pos < fresh.len() {
            match fresh[pos..].iter().position(|b| *b == b'\n') {
                Some(n) => {
                    line_no += 1;
                    if let Some(rec) = parse(&fresh[pos..pos + n]) {
                        self.add_entry(c, line_no, rec);
                    }
                    pos += n + 1;
                    consumed += n + 1;
                }
                None => {
                    // An unterminated last line counts when it is a whole entry, the way the full scan counted it.
                    if let Some(rec) = parse(&fresh[pos..]) {
                        line_no += 1;
                        self.add_entry(c, line_no, rec);
                        consumed += fresh.len() - pos;
                        self.clusters[c].open = true;
                    }
                    break;
                }
            }
        }
        let upto = keep as usize + consumed;
        let cl = &mut self.clusters[c];
        cl.lines = line_no;
        cl.offset += consumed as u64;
        cl.tail = buf[upto.saturating_sub(TAIL_CHECK)..upto].to_vec();
        cl.stamp = if consumed == buf.len() - keep as usize { Some((len, mtime)) } else { None };
        true
    }

    fn register(&mut self, dir: &Path, name: &str) -> usize {
        if let Some(i) = self.by_name.get(name) {
            return *i;
        }
        let i = self.clusters.len();
        self.clusters.push(Cluster { name: name.to_string(), path: dir.join(name).join("memory.log"), offset: 0, tail: Vec::new(), lines: 0, open: false, per_level: [0; 4], stamp: None });
        self.by_name.insert(name.to_string(), i);
        i
    }

    /// Brings the cache up to date for `only` (one cluster) or for every cluster folder. `false` asks for a rebuild.
    fn refresh(&mut self, dir: &Path, only: Option<&str>) -> bool {
        match only {
            Some(name) => {
                let c = self.register(dir, name);
                self.read_cluster(c)
            }
            None => {
                let names: Vec<String> = match fs::read_dir(dir) {
                    Ok(read) => read.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().to_string()).collect(),
                    Err(_) => Vec::new(),
                };
                let listed: HashSet<&str> = names.iter().map(String::as_str).collect();
                // A cluster that was known and is gone: its entries must leave the cache.
                if self.clusters.iter().any(|c| c.offset > 0 && !listed.contains(c.name.as_str())) {
                    return false;
                }
                for name in &names {
                    let c = self.register(dir, name);
                    if !self.read_cluster(c) {
                        return false;
                    }
                }
                true
            }
        }
    }

    /// Ascending ids of the entries that hold `word` as a substring of their lowercased text: the posting lists of
    /// every vocabulary token that contains it.
    fn ids_of(&self, word: &str) -> Vec<u32> {
        join(self.postings.iter().filter(|(tok, _)| tok.contains(word)).map(|(_, l)| l).collect())
    }
}

fn join(lists: Vec<&Vec<u32>>) -> Vec<u32> {
    match lists.len() {
        0 => Vec::new(),
        1 => lists[0].clone(),
        _ => {
            let mut all: Vec<u32> = lists.into_iter().flatten().copied().collect();
            all.sort_unstable();
            all.dedup();
            all
        }
    }
}

fn intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (small, big) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    small.iter().copied().filter(|id| big.binary_search(id).is_ok()).collect()
}

/// The entries of the logs that hold every word, newest first (cluster name and line break ties), or, when none does,
/// the entries that hold the rarest words, best first. `words` are lowercase. `only` limits the search to one cluster.
/// The result is the one the full scan of every log gave.
pub fn search(ctx: &Ctx, words: &[&str], l_max: u8, only: Option<&str>, limit: usize) -> Found {
    let dir = clusters_dir(ctx);
    let mut all = caches().lock().unwrap_or_else(|e| e.into_inner());
    let ix = all.entry(dir.clone()).or_default();
    if !ix.refresh(&dir, only) {
        *ix = LogIndex::default();
        ix.refresh(&dir, only);
    }
    let ix = &*ix;
    let only_id: Option<usize> = match only {
        Some(name) => match ix.by_name.get(name) {
            Some(i) => Some(*i),
            None => return Found { mode: "all-words", total: 0, hits: Vec::new() },
        },
        None => None,
    };
    let ok = |id: u32| -> bool {
        let e = &ix.entries[id as usize];
        e.level <= l_max && only_id.is_none_or(|c| e.cluster as usize == c)
    };
    // How many entries the scan would have looked at.
    let universe: usize = ix.clusters.iter().enumerate().filter(|(i, _)| only_id.is_none_or(|c| c == *i)).map(|(_, c)| c.per_level[..=l_max as usize].iter().sum::<usize>()).sum();

    let mut lists: Vec<Vec<u32>> = words.iter().map(|w| ix.ids_of(w)).collect();
    lists.sort_by_key(|l| l.len());
    let mut picked: Vec<u32> = match lists.split_first() {
        Some((first, rest)) => rest.iter().fold(first.clone(), |acc, l| intersect(&acc, l)),
        None => Vec::new(),
    };
    picked.retain(|id| ok(*id));

    let mut mode = "all-words";
    let mut scores: HashMap<u32, f64> = HashMap::new();
    if picked.is_empty() {
        // The paraphrase fallback: only words that discriminate (found in at most 5 percent of the entries, at least
        // 3 entries allowed) select and rank, each weighted by its rarity.
        let content: Vec<&str> = words.iter().copied().filter(|w| w.chars().count() > 1 && !crate::graph::FIND_STOP.contains(w)).collect();
        let limit_df = (universe / 20).max(3);
        let mut weighted: Vec<(f64, Vec<u32>)> = Vec::new();
        for w in content {
            let mut ids = ix.ids_of(w);
            ids.retain(|id| ok(*id));
            let df = ids.len();
            if df >= 1 && df <= limit_df {
                weighted.push(((1.0 + universe as f64 / df as f64).ln(), ids));
            }
        }
        for (idf, ids) in &weighted {
            for id in ids {
                *scores.entry(*id).or_insert(0.0) += idf;
            }
        }
        picked = scores.iter().filter(|(_, s)| **s > 0.0).map(|(id, _)| *id).collect();
        mode = "ranked";
    }
    let total = picked.len();
    let by_line = |a: u32, b: u32| {
        let (x, y) = (&ix.entries[a as usize], &ix.entries[b as usize]);
        ix.clusters[x.cluster as usize].name.cmp(&ix.clusters[y.cluster as usize].name).then_with(|| x.line.cmp(&y.line))
    };
    let order = |a: &u32, b: &u32| {
        let (x, y) = (&ix.entries[*a as usize], &ix.entries[*b as usize]);
        if mode == "ranked" {
            let (sa, sb) = (scores[a], scores[b]);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal).then_with(|| y.t.cmp(&x.t)).then_with(|| by_line(*a, *b))
        } else {
            y.t.cmp(&x.t).then_with(|| by_line(*a, *b))
        }
    };
    // Only the first `limit` entries are needed: select them first, then sort just those.
    if picked.len() > limit {
        picked.select_nth_unstable_by(limit.max(1) - 1, order);
        picked.truncate(limit);
    }
    picked.sort_by(order);
    let hits = picked.iter().map(|id| {
        let e = &ix.entries[*id as usize];
        Rec { cluster: ix.clusters[e.cluster as usize].name.clone(), t: e.t, level: e.level, line: e.line as usize, text: e.text.clone() }
    }).collect();
    Found { mode, total, hits }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn project(tag: &str) -> (PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("penelope-logindex-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        (dir, ctx)
    }

    fn line(t: u64, level: u8, text: &str) -> String {
        format!("{}\n", serde_json::json!({"t": t, "C": "x", "L": level, "text": text}))
    }

    /// The scan that `memory_search` ran before the cache existed: every log read, every word matched by substring.
    fn scan(ctx: &Ctx, words: &[&str], l_max: u8, only: Option<&str>) -> (&'static str, Vec<(String, usize)>) {
        let dir = clusters_dir(ctx);
        let mut names: Vec<String> = fs::read_dir(&dir).unwrap().flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().to_string()).collect();
        names.sort();
        if let Some(o) = only {
            names = vec![o.to_string()];
        }
        let mut all: Vec<(String, usize, u64, u8, String)> = Vec::new();
        for n in &names {
            let Ok(bytes) = fs::read(dir.join(n).join("memory.log")) else { continue };
            for (i, l) in String::from_utf8_lossy(&bytes).lines().enumerate() {
                if let Some((t, level, text)) = parse(l.as_bytes()) {
                    if level <= l_max {
                        all.push((n.clone(), i + 1, t, level, text));
                    }
                }
            }
        }
        let lowered: Vec<String> = all.iter().map(|e| e.4.to_lowercase()).collect();
        let mut picked: Vec<usize> = (0..all.len()).filter(|&i| words.iter().all(|w| lowered[i].contains(w))).collect();
        let mut mode = "all-words";
        if picked.is_empty() {
            let content: Vec<&str> = words.iter().copied().filter(|w| w.chars().count() > 1 && !crate::graph::FIND_STOP.contains(w)).collect();
            let limit_df = (all.len() / 20).max(3);
            let weighted: Vec<(&str, f64)> = content.iter().filter_map(|w| {
                let df = lowered.iter().filter(|t| t.contains(w)).count();
                (df >= 1 && df <= limit_df).then(|| (*w, (1.0 + all.len() as f64 / df as f64).ln()))
            }).collect();
            let mut ranked: Vec<(f64, usize)> = (0..all.len()).filter_map(|i| {
                let score: f64 = weighted.iter().filter(|(w, _)| lowered[i].contains(w)).map(|(_, idf)| idf).sum();
                (score > 0.0).then_some((score, i))
            }).collect();
            ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| all[b.1].2.cmp(&all[a.1].2)));
            picked = ranked.into_iter().map(|(_, i)| i).collect();
            mode = "ranked";
        }
        let mut hits: Vec<&(String, usize, u64, u8, String)> = picked.into_iter().map(|i| &all[i]).collect();
        if mode == "all-words" {
            hits.sort_by(|x, y| y.2.cmp(&x.2).then_with(|| x.0.cmp(&y.0)).then_with(|| x.1.cmp(&y.1)));
        }
        (mode, hits.iter().map(|h| (h.0.clone(), h.1)).collect())
    }

    fn ids(found: &Found) -> Vec<(String, usize)> {
        found.hits.iter().map(|h| (h.cluster.clone(), h.line)).collect()
    }

    #[test]
    fn the_cache_answers_like_the_full_scan_also_while_logs_grow() {
        let (dir, ctx) = project("equal");
        let cdir = clusters_dir(&ctx);
        let vocab = ["alpha", "beta", "gamma", "delta", "port", "owner", "parser", "mcp", "Host-Name", "a.b", "x/y", "zq9"];
        let mut seed = 7u64;
        let mut next = |n: usize| { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); ((seed >> 33) as usize) % n };
        for c in 0..6 {
            fs::create_dir_all(cdir.join(format!("c{}-1", c))).unwrap();
        }
        let queries: Vec<Vec<&str>> = vec![vec!["alpha"], vec!["alpha", "port"], vec!["par"], vec!["host-name"], vec!["a.b", "zq9"], vec!["owner", "zq9", "gamma"], vec!["nothing"], vec!["x/y"], vec!["ort", "ph"], vec!["who", "is", "zq9"]];
        for round in 0..6 {
            for c in 0..6 {
                let mut f = fs::OpenOptions::new().create(true).append(true).open(cdir.join(format!("c{}-1", c)).join("memory.log")).unwrap();
                for _ in 0..40 {
                    let words: Vec<&str> = (0..4).map(|_| vocab[next(vocab.len())]).collect();
                    let t = 1000 + next(30) as u64;
                    f.write_all(line(t, next(4) as u8, &format!("ENT: {}\nATT: {}\nVAL: {}", words[0], words[1], words[2..].join(" "))).as_bytes()).unwrap();
                }
                if round == 2 && c == 1 {
                    f.write_all(b"not json\n\n{\"t\": 5}\n").unwrap();
                }
            }
            for q in &queries {
                for (l_max, only) in [(3u8, None), (1, None), (3, Some("c2-1")), (0, Some("c4-1"))] {
                    let got = search(&ctx, q, l_max, only, 10_000);
                    let (mode, want) = scan(&ctx, q, l_max, only);
                    assert_eq!(got.mode, mode, "round {} query {:?}", round, q);
                    assert_eq!(ids(&got), want, "round {} query {:?} l_max {} only {:?}", round, q, l_max, only);
                    assert_eq!(got.total, want.len());
                    let few = search(&ctx, q, l_max, only, 7);
                    assert_eq!(ids(&few), want.iter().take(7).cloned().collect::<Vec<_>>(), "limit 7: round {} query {:?}", round, q);
                }
            }
        }
        // a new cluster appears, one shrinks, one disappears
        fs::create_dir_all(cdir.join("c9-1")).unwrap();
        fs::write(cdir.join("c9-1").join("memory.log"), line(2000, 1, "ENT: alpha\nATT: zq9")).unwrap();
        fs::write(cdir.join("c0-1").join("memory.log"), line(1, 1, "ENT: alpha only")).unwrap();
        fs::remove_dir_all(cdir.join("c5-1")).unwrap();
        for q in &queries {
            assert_eq!(ids(&search(&ctx, q, 3, None, 10_000)), scan(&ctx, q, 3, None).1, "after changes: {:?}", q);
        }
        // an unterminated last line that is a whole entry counts, and is not counted twice once it is closed
        let mut f = fs::OpenOptions::new().append(true).open(cdir.join("c9-1").join("memory.log")).unwrap();
        f.write_all(line(2001, 1, "ENT: alpha tail").trim_end().as_bytes()).unwrap();
        assert_eq!(ids(&search(&ctx, &["tail"], 3, None, 10)), scan(&ctx, &["tail"], 3, None).1);
        assert_eq!(search(&ctx, &["tail"], 3, None, 10).total, 1);
        f.write_all(b"\n").unwrap();
        f.write_all(line(2002, 1, "ENT: alpha after").as_bytes()).unwrap();
        assert_eq!(ids(&search(&ctx, &["alpha"], 3, Some("c9-1"), 10)), scan(&ctx, &["alpha"], 3, Some("c9-1")).1);
        assert_eq!(search(&ctx, &["tail"], 3, None, 10).total, 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
