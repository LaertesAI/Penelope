//! The knowledge graph over the memory of Penelope.
//!
//! One function, `Graph::build`, reads three sources and makes one graph:
//! - the project memory (`.penelope/memory`) and the shared memory (`~/.penelope/global-memory`): every waypoint is a
//!   node, its notes are the text of the node;
//! - the cluster memory logs (`.penelope/clusters/ID/memory.log`): every entry is a node.
//!
//! Edges: `child` (waypoint to child waypoint), `mention` (a `[[name]]` reference, or the id or a long unique title of
//! another waypoint written in the text), `file` (a node names a file path, so it points at a file node; two nodes that
//! name the same path are two steps apart through that node) and `link` (a node contains a URL, so it points at a link
//! node). Nothing here calls a model or the network.
//!
//! Levels: a waypoint holds notes of the person (level 3, as `mitos::origin_level` says for `memory_go`). A cluster
//! entry keeps the level of its log line. A file node is level 1, a link node level 0.
//!
//! `find` is the pointer behind the `memory_find` tool: it returns ids, titles, one line and a path, never a whole note.

use crate::config::Ctx;
use crate::memory::Memory;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const TEXT_CAP: usize = 4000;
const LOG_TAIL: usize = 500;
const DAY: u64 = 86_400;
/// A pointer needs at least this score, see `Graph::find`.
pub const FIND_THRESHOLD: f64 = 0.2;
const FILE_EXTENSIONS: &[&str] = &["rs", "md", "toml", "json", "py", "ts", "tsx", "js", "jsx", "txt", "yaml", "yml", "sh", "html", "css",
    "lock", "cfg", "ini", "c", "h", "cpp", "go", "java", "kt", "rb", "sql", "pdf", "log", "csv", "tex", "swift", "dart", "lua"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Note,
    Rule,
    ClusterEntry,
    File,
    Link,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Note => "note",
            Kind::Rule => "rule",
            Kind::ClusterEntry => "cluster-entry",
            Kind::File => "file",
            Kind::Link => "link",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    Project,
    Global,
    Cluster,
    /// A file or a link node, made from the text of other nodes.
    Derived,
}

impl Scope {
    pub fn name(self) -> &'static str {
        match self {
            Scope::Project => "project",
            Scope::Global => "global",
            Scope::Cluster => "cluster",
            Scope::Derived => "derived",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum EdgeKind {
    Child,
    Mention,
    File,
    Link,
}

impl EdgeKind {
    pub fn name(self) -> &'static str {
        match self {
            EdgeKind::Child => "child",
            EdgeKind::Mention => "mention",
            EdgeKind::File => "file",
            EdgeKind::Link => "link",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    /// `p:rust/errors`, `g:rules/style`, `c:CLUSTER:LINE`, `f:src/main.rs`, `u:https://...`
    pub id: String,
    pub title: String,
    pub kind: Kind,
    pub scope: Scope,
    /// Origin level, 0 outside data to 3 person.
    pub level: u8,
    pub uses: u64,
    /// Seconds since the epoch: when the node first appeared (file creation time where the system knows it).
    pub added: u64,
    /// Seconds since the epoch: the last change.
    pub changed: u64,
    pub text: String,
    /// The notes file, the log line, the file path or the URL.
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub kind: EdgeKind,
}

#[derive(Clone, Debug)]
pub struct Neighbour {
    pub id: String,
    /// True when the edge leaves the node asked about.
    pub outgoing: bool,
    pub kind: EdgeKind,
}

pub struct Stats {
    pub nodes: usize,
    pub edges: usize,
    pub by_kind: BTreeMap<&'static str, usize>,
    pub added_7d: usize,
    pub truncated: bool,
}

pub struct Pointer {
    pub id: String,
    pub title: String,
    pub line: String,
    pub path: String,
    pub level: u8,
    pub scope: &'static str,
    pub kind: &'static str,
    pub score: f64,
}

pub struct Opts {
    /// The most waypoints and entries. File and link nodes are capped at half of it.
    pub max_nodes: usize,
    /// How many of the newest lines of each cluster log become entries.
    pub log_tail: usize,
    /// Whether `[[name]]`, id and title mentions become edges. A search does not read edges, and the pass over every
    /// word of every note is the most expensive part of building the graph.
    pub mentions: bool,
    /// Whether the notes of the person (level 3) are read at all. An export without `--include-person` does not read
    /// them, so they cannot fill the cap and leave no room for the entries that may leave.
    pub person: bool,
    pub now: u64,
}

impl Opts {
    pub fn standard() -> Opts {
        Opts { max_nodes: 3000, log_tail: LOG_TAIL, mentions: true, person: true, now: now() }
    }

    /// For `find`: every waypoint and every log line. The view and the export keep the cap, a search must not: at
    /// 10,000 notes the cap hid 70 percent of them from `memory_find`.
    pub fn for_find() -> Opts {
        Opts { max_nodes: 2_000_000, log_tail: usize::MAX, mentions: false, person: true, now: now() }
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Default)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    /// How many waypoints and entries exist before the cap cut the list.
    pub total: usize,
    pub truncated: bool,
    /// Built without the `link_text` pass: no derived file/link nodes until a query asks for them.
    pub lean: bool,
    index: HashMap<String, usize>,
    adjacent: Vec<Vec<usize>>,
    /// The word lists of `find`, built on the first search and kept as long as the graph.
    finder: std::sync::OnceLock<FindIndex>,
    /// Per waypoint node: modification time (ns) and size of its notes file when the node was read. `update` compares
    /// them to find the waypoints that changed since.
    stamps: HashMap<String, (u128, u64)>,
}

/// Word lists of a graph for `find`: which nodes hold a word in the title, in the id, in the text, or a word with the
/// same first 5 letters. A query looks at the nodes of its own words, not at every node.
#[derive(Default)]
struct FindIndex {
    title: HashMap<String, Vec<u32>>,
    id: HashMap<String, Vec<u32>>,
    body: HashMap<String, Vec<u32>>,
    stem: HashMap<String, Vec<u32>>,
    /// The lower-case path of every node, for the rule that a query word of 4 letters or more inside a path counts.
    path: Vec<String>,
}

impl FindIndex {
    fn put(map: &mut HashMap<String, Vec<u32>>, word: &str, i: u32) {
        match map.get_mut(word) {
            Some(list) => {
                if list.last() != Some(&i) {
                    list.push(i);
                }
            }
            None => {
                map.insert(word.to_string(), vec![i]);
            }
        }
    }

    fn add_text(&mut self, i: u32, text: &str) {
        for w in tokens(&text.to_lowercase()) {
            FindIndex::put(&mut self.body, w, i);
            FindIndex::put(&mut self.stem, &stem5(w), i);
        }
    }

    /// Takes node `i` out of the lists of the words of its old text. A list may stay empty; `find` does not mind.
    fn remove_text(&mut self, i: u32, text: &str) {
        for w in tokens(&text.to_lowercase()) {
            if let Some(list) = self.body.get_mut(w) {
                list.retain(|&x| x != i);
            }
            if let Some(list) = self.stem.get_mut(&stem5(w)) {
                list.retain(|&x| x != i);
            }
        }
    }

    /// Adds the node that sits at position `i` (the next free one).
    fn add_node(&mut self, i: u32, n: &Node) {
        for w in tokens(&n.title.to_lowercase()) {
            FindIndex::put(&mut self.title, w, i);
        }
        for part in n.id.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|s| !s.is_empty()) {
            FindIndex::put(&mut self.id, part, i);
        }
        self.add_text(i, &n.text);
        self.path.push(n.path.to_lowercase());
    }
}

/// The words of a lower-case text: runs of letters, digits, `+` and `#`.
fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '+' || c == '#')).filter(|w| !w.is_empty())
}

fn stem5(w: &str) -> String {
    w.chars().take(5).collect()
}

/// Words that carry no search meaning in a question. They would only dilute the score of the words that do.
pub(crate) const FIND_STOP: &[&str] = &[
    "the", "and", "for", "with", "der", "die", "das", "und", "was", "wie", "how", "what", "which", "who", "whom", "whose", "where", "when", "why",
    "is", "are", "was", "were", "be", "has", "have", "had", "does", "do", "did", "of", "to", "an", "as", "its", "it", "one", "tell", "me",
    "about", "in", "on", "at", "by", "or", "this", "that", "these", "those", "my", "your", "from", "into", "can", "you", "please", "show",
    "wer", "welche", "welcher", "welches", "wo", "wann", "warum", "ist", "sind", "hat", "haben", "ein", "eine", "einen", "mit", "von", "zu",
    "im", "auf", "fuer", "bitte", "sag", "mir", "ueber", "nicht", "auch",
];

fn secs(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn one_line(text: &str, max: usize) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    cut(flat.split_whitespace().collect::<Vec<_>>().join(" ").as_str(), max)
}

struct Patterns {
    wiki: Regex,
    url: Regex,
    file: Regex,
    token: Regex,
}

impl Patterns {
    fn new() -> Patterns {
        Patterns {
            wiki: Regex::new(r"\[\[([^\[\]\n]{1,120})\]\]").unwrap(),
            url: Regex::new(r#"https?://[^\s<>"'`\]\)]+"#).unwrap(),
            file: Regex::new(r"[A-Za-z0-9_~@+.-]+(?:/[A-Za-z0-9_@+.-]+)*\.[A-Za-z][A-Za-z0-9]{0,4}").unwrap(),
            token: Regex::new(r"[\p{L}\p{N}][\p{L}\p{N}_./-]*").unwrap(),
        }
    }
}

fn patterns() -> &'static Patterns {
    static P: std::sync::OnceLock<Patterns> = std::sync::OnceLock::new();
    P.get_or_init(Patterns::new)
}

fn trim_url(url: &str) -> String {
    url.trim_end_matches(|c: char| ".,;:!?)>]}'\"`".contains(c)).to_string()
}

/// File paths named in a text, URLs left out. A name without a slash needs a known extension.
fn file_paths(p: &Patterns, text: &str) -> Vec<String> {
    let blank = p.url.replace_all(text, " ");
    let mut out: Vec<String> = Vec::new();
    for m in p.file.find_iter(&blank) {
        let raw = m.as_str().trim_start_matches("./").trim_matches(|c| c == '.' || c == '-');
        if raw.is_empty() || raw.contains("..") || (raw.starts_with('~') && !raw.starts_with("~/")) {
            continue;
        }
        let ext = raw.rsplit('.').next().unwrap_or("").to_lowercase();
        let stem = raw.rsplit_once('.').map(|(s, _)| s).unwrap_or("");
        if stem.is_empty() || stem.chars().all(|c| c.is_ascii_digit() || c == '.') {
            continue;
        }
        if !raw.contains('/') && !FILE_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        if !out.iter().any(|x| x == raw) {
            out.push(raw.to_string());
        }
    }
    out
}

fn urls(p: &Patterns, text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in p.url.find_iter(text) {
        let u = trim_url(m.as_str());
        if u.len() > "https://".len() && !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

fn read_json(path: &Path) -> Value {
    fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null)
}

fn notes_file(dir: &Path, id: &str) -> PathBuf {
    let name = if id.is_empty() { "start".to_string() } else { id.replace('/', "__") };
    dir.join("notes").join(format!("{}.md", name))
}

fn is_rule(id: &str, notes: &[String]) -> bool {
    (!notes.is_empty() && (id == "rules" || id.starts_with("rules/"))) || notes.iter().any(|n| crate::memory::scope_for(n) == "global")
}

fn file_stamp(path: &Path) -> (u128, u64) {
    let m = fs::metadata(path).ok();
    let t = m.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
    (t, m.map(|m| m.len()).unwrap_or(0))
}

/// The node of one waypoint, or none for the start of a memory that holds nothing. `prefix` is `p` or `g`.
fn waypoint_node(m: &Memory, prefix: &str, scope: Scope, id: &str, uses: &Value, fallback_time: u64) -> Option<Node> {
    let notes = m.notes_at(id);
    if id.is_empty() && notes.is_empty() && m.kids(id).is_empty() {
        return None;
    }
    let file = notes_file(&m.dir, id);
    let meta = fs::metadata(&file).ok();
    let changed = meta.as_ref().and_then(|x| x.modified().ok()).map(secs).unwrap_or(fallback_time);
    let added = meta.as_ref().and_then(|x| x.created().ok()).map(secs).unwrap_or(changed).min(changed);
    Some(Node {
        title: m.title(id),
        kind: if is_rule(id, &notes) { Kind::Rule } else { Kind::Note },
        scope,
        level: 3,
        uses: uses[id].as_u64().unwrap_or(0),
        added,
        changed,
        text: cut(&notes.join("\n"), TEXT_CAP),
        path: file.file_name().map(|n| format!("{}/notes/{}", if scope == Scope::Global { "global-memory" } else { "memory" }, n.to_string_lossy())).unwrap_or_default(),
        id: format!("{}:{}", prefix, id),
    })
}

/// The waypoints of one memory as nodes and child edges. `prefix` is `p` or `g`.
fn memory_nodes(m: &Memory, prefix: &str, scope: Scope, fallback_time: u64, out: &mut Vec<Node>, edges: &mut Vec<Edge>, stamps: &mut HashMap<String, (u128, u64)>) {
    let uses = read_json(&m.dir.join("uses.json"));
    let mut ids = vec![String::new()];
    ids.extend(m.waypoints());
    for id in ids {
        let Some(node) = waypoint_node(m, prefix, scope, &id, &uses, fallback_time) else { continue };
        stamps.insert(node.id.clone(), file_stamp(&notes_file(&m.dir, &id)));
        for kid in m.kids(&id) {
            edges.push(Edge { from: node.id.clone(), to: format!("{}:{}", prefix, kid), kind: EdgeKind::Child });
        }
        out.push(node);
    }
}

/// The entry of one log line (`index` counts from 0), or none for a line that is no entry.
fn log_node(name: &str, index: usize, line: &str) -> Option<Node> {
    let v = serde_json::from_str::<Value>(line).ok()?;
    let text = v["text"].as_str()?;
    let field = |key: &str| text.lines().find_map(|l| l.strip_prefix(format!("{}: ", key).as_str())).map(str::to_string);
    let title = field("ENT").filter(|t| !t.trim().is_empty()).unwrap_or_else(|| text.to_string());
    let t = v["t"].as_u64().unwrap_or(0);
    Some(Node {
        id: format!("c:{}:{}", name, index + 1),
        title: one_line(&title, 60),
        kind: Kind::ClusterEntry,
        scope: Scope::Cluster,
        level: v["L"].as_u64().unwrap_or(3).min(3) as u8, // a line without L: unknown origin, treated as a person's
        uses: 0,
        added: t,
        changed: t,
        text: cut(text, TEXT_CAP),
        path: format!("clusters/{}/memory.log:{}", name, index + 1),
    })
}

/// The newest entries of every cluster log, each with its line number as the log counts it.
fn cluster_nodes(ctx: &Ctx, tail: usize) -> Vec<Node> {
    let dir = ctx.root.join("clusters");
    let Ok(read) = fs::read_dir(&dir) else { return Vec::new() };
    let mut names: Vec<String> = read.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().to_string()).collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if name.starts_with("eval-") {
            continue;
        }
        let Ok(bytes) = fs::read(dir.join(&name).join("memory.log")) else { continue };
        let body = String::from_utf8_lossy(&bytes).into_owned();
        let lines: Vec<(usize, &str)> = body
            .lines()
            .enumerate()
            .filter(|(_, line)| !line.contains("## Prefetched Project Context"))
            .collect();
        let from = lines.len().saturating_sub(tail);
        out.extend(lines[from..].iter().filter_map(|(i, line)| log_node(&name, *i, line)));
    }
    out
}

impl Graph {
    pub fn build(ctx: &Ctx) -> Graph {
        Graph::build_with(ctx, &Opts::standard())
    }

    pub fn build_with(ctx: &Ctx, opts: &Opts) -> Graph {
        Graph::build_inner(ctx, opts, true)
    }

    /// Fabrik-H8.3: the same nodes as `build_with`, without the cross-link pass. `find` reads only the nodes and the
    /// word lists, so a search for names and text needs no derived file/link nodes. The cache marks the result so a
    /// query that names a path or URL can ask for the full graph instead.
    pub fn build_lean(ctx: &Ctx) -> Graph {
        Graph::build_inner(ctx, &Opts::for_find(), false)
    }

    fn build_inner(ctx: &Ctx, opts: &Opts, links: bool) -> Graph {
        let mut nodes: Vec<Node> = Vec::new();
        let mut edges: Vec<Edge> = Vec::new();
        let mut stamps: HashMap<String, (u128, u64)> = HashMap::new();
        let project = Memory::open(&ctx.root);
        let shared = crate::memory::shared(ctx);
        let stamp = |dir: &Path| fs::metadata(dir.join("map.json")).and_then(|m| m.modified()).map(secs).unwrap_or(opts.now);
        if opts.person {
            let _t = crate::timing::span("graph build: waypoints");
            memory_nodes(&project, "p", Scope::Project, stamp(&project.dir), &mut nodes, &mut edges, &mut stamps);
            memory_nodes(&shared, "g", Scope::Global, stamp(&shared.dir), &mut nodes, &mut edges, &mut stamps);
        }
        let _t_entries = crate::timing::span("graph build: cluster logs");
        let mut entries = cluster_nodes(ctx, opts.log_tail);
        entries.extend(blob_nodes(ctx));
        drop(_t_entries);
        entries.sort_by(|a, b| b.changed.cmp(&a.changed).then_with(|| a.id.cmp(&b.id)));
        let total = nodes.len() + entries.len();
        let room = opts.max_nodes.saturating_sub(nodes.len());
        let truncated_entries = entries.len() > room;
        entries.truncate(room);
        nodes.truncate(opts.max_nodes);
        nodes.extend(entries);
        let mut graph = Graph { nodes, edges, total, truncated: total > opts.max_nodes || truncated_entries, stamps, ..Graph::default() };
        graph.reindex();
        // A child edge to a waypoint the cap cut would point nowhere.
        let known: HashSet<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
        graph.edges.retain(|e| known.contains(e.to.as_str()) && known.contains(e.from.as_str()));
        if links {
            let _t = crate::timing::span("graph build: link_text");
            graph.link_text(opts.max_nodes, opts.mentions);
        }
        graph.lean = !links;
        let _t = crate::timing::span("graph build: reindex");
        graph.reindex();
        drop(_t);
        graph
    }

    /// Cross-links from the text of the nodes: `[[name]]`, ids, titles, file paths and URLs.
    fn link_text(&mut self, max_nodes: usize, mentions: bool) {
        let p = Patterns::new();
        let primary: Vec<usize> = (0..self.nodes.len()).collect();
        // names that point at a waypoint: the id without its prefix, and the vault form with " · "
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_title: HashMap<String, Vec<usize>> = HashMap::new();
        for &i in &primary {
            let n = &self.nodes[i];
            if n.kind == Kind::ClusterEntry {
                by_title.entry(n.title.to_lowercase()).or_default().push(i);
                continue;
            }
            let bare = n.id.split_once(':').map(|(_, r)| r).unwrap_or("").to_lowercase();
            if bare.is_empty() {
                continue; // the start of a memory is no pointer target
            }
            by_name.entry(bare.clone()).or_default().push(i);
            by_name.entry(bare.replace('/', " · ")).or_default().push(i);
            by_title.entry(n.title.to_lowercase()).or_default().push(i);
        }
        let mut seen: HashSet<(String, String, u8)> = HashSet::new();
        let mut extra_nodes: Vec<Node> = Vec::new();
        let mut extra_edges: Vec<Edge> = Vec::new();
        let mut derived: HashMap<String, usize> = HashMap::new();
        // per derived node: (highest level, newest change, oldest change) over the nodes below level 3 that name it,
        // and the newest change over the person nodes that name it
        let mut open: Vec<Option<(u8, u64, u64)>> = Vec::new();
        let mut person_changed: Vec<u64> = Vec::new();
        let derived_cap = (max_nodes / 2).max(1);
        let edge_cap = max_nodes.saturating_mul(4).max(100);
        for &i in &primary {
            let (id, text, scope, changed, level) = {
                let n = &self.nodes[i];
                (n.id.clone(), n.text.clone(), n.scope, n.changed, n.level)
            };
            if text.is_empty() {
                continue;
            }
            let mut push = |to: String, kind: EdgeKind, extra_edges: &mut Vec<Edge>| {
                if to != id && extra_edges.len() < edge_cap && seen.insert((id.clone(), to.clone(), kind as u8)) {
                    extra_edges.push(Edge { from: id.clone(), to, kind });
                }
            };
            // [[name]] and the plain words of a name
            for c in p.wiki.captures_iter(if mentions { &text } else { "" }) {
                let raw = c[1].split('|').next().unwrap_or("").split('#').next().unwrap_or("").trim().to_lowercase();
                let raw = raw.replace(" · ", "/");
                let hit = by_name.get(&raw).or_else(|| by_name.get(&raw.replace('/', " · "))).or_else(|| by_title.get(&raw));
                if let Some(list) = hit {
                    // the same scope first, so a wiki link in a project note finds the project waypoint
                    let pick = list.iter().find(|&&j| self.nodes[j].scope == scope).or_else(|| list.first());
                    if let Some(&j) = pick {
                        push(self.nodes[j].id.clone(), EdgeKind::Mention, &mut extra_edges);
                    }
                }
            }
            for t in p.token.find_iter(if mentions { &text } else { "" }) {
                let token = t.as_str().trim_end_matches(|c| "./-".contains(c)).to_lowercase();
                let long_id = token.contains('/') && token.len() >= 5;
                if let Some(list) = by_name.get(&token).filter(|_| long_id) {
                    let pick = list.iter().find(|&&j| self.nodes[j].scope == scope).or_else(|| list.first());
                    if let Some(&j) = pick {
                        push(self.nodes[j].id.clone(), EdgeKind::Mention, &mut extra_edges);
                    }
                } else if token.chars().count() >= 5 && !token.contains('/') {
                    // a title counts when it names exactly one waypoint: "errors" in two branches is not a pointer
                    if let Some(list) = by_title.get(&token).filter(|l| l.len() == 1 && self.nodes[l[0]].kind != Kind::ClusterEntry) {
                        push(self.nodes[list[0]].id.clone(), EdgeKind::Mention, &mut extra_edges);
                    }
                }
            }
            for (kind, edge, prefix, values) in [(Kind::File, EdgeKind::File, "f", file_paths(&p, &text)), (Kind::Link, EdgeKind::Link, "u", urls(&p, &text))] {
                for v in values {
                    let key = format!("{}:{}", prefix, v);
                    let at = match derived.get(&key) {
                        Some(&at) => at,
                        None if derived.len() < derived_cap => {
                            extra_nodes.push(Node {
                                id: key.clone(), title: if kind == Kind::File { v.rsplit('/').next().unwrap_or(&v).to_string() } else { cut(v.trim_start_matches("https://").trim_start_matches("http://"), 60) },
                                kind, scope: Scope::Derived, level: 3, uses: 0, added: 0, changed: 0,
                                text: String::new(), path: v.clone(),
                            });
                            derived.insert(key.clone(), extra_nodes.len() - 1);
                            open.push(None);
                            person_changed.push(0);
                            extra_nodes.len() - 1
                        }
                        None => {
                            self.truncated = true;
                            continue;
                        }
                    };
                    if level < 3 {
                        let o = open[at].get_or_insert((0, 0, u64::MAX));
                        *o = (o.0.max(level), o.1.max(changed), o.2.min(changed));
                    } else {
                        person_changed[at] = person_changed[at].max(changed);
                    }
                    push(key, edge, &mut extra_edges);
                }
            }
        }
        // A derived node has the highest level of the nodes below 3 that name it and their times; only if person nodes
        // alone name it, it is level 3 and takes their time, so it never reaches an export without them.
        for (n, (o, p)) in extra_nodes.iter_mut().zip(open.iter().zip(person_changed.iter())) {
            match o {
                Some((level, newest, oldest)) => {
                    n.level = *level;
                    n.changed = *newest;
                    n.added = *oldest;
                }
                None => {
                    n.level = 3;
                    n.changed = *p;
                    n.added = *p;
                }
            }
        }
        self.nodes.extend(extra_nodes);
        self.edges.extend(extra_edges);
    }

    /// Adds a node at the end, with its slot in the index and in the word lists if those exist.
    fn push_node(&mut self, n: Node) -> usize {
        let at = self.nodes.len();
        if let Some(ix) = self.finder.get_mut() {
            ix.add_node(at as u32, &n);
        }
        self.index.insert(n.id.clone(), at);
        self.adjacent.push(Vec::new());
        self.nodes.push(n);
        at
    }

    fn push_edge(&mut self, from: usize, to: usize, kind: EdgeKind) {
        let e = self.edges.len();
        self.edges.push(Edge { from: self.nodes[from].id.clone(), to: self.nodes[to].id.clone(), kind });
        self.adjacent[from].push(e);
        self.adjacent[to].push(e);
    }

    /// The file and link edges of one node added after the build, with the same rules for the derived nodes as
    /// `link_text`: a derived node has the highest level of the nodes below 3 that name it and their times, or level 3
    /// and the newest time of the person nodes if only those name it.
    fn link_new(&mut self, at: usize, p: &Patterns) {
        let (id, text, changed, level) = {
            let n = &self.nodes[at];
            (n.id.clone(), n.text.clone(), n.changed, n.level)
        };
        if text.is_empty() {
            return;
        }
        for (kind, edge, prefix, values) in [(Kind::File, EdgeKind::File, "f", file_paths(p, &text)), (Kind::Link, EdgeKind::Link, "u", urls(p, &text))] {
            for v in values {
                let key = format!("{}:{}", prefix, v);
                if key == id {
                    continue;
                }
                let to = match self.index.get(&key).copied() {
                    Some(to) => {
                        let d = &mut self.nodes[to];
                        if d.level == 3 && level < 3 {
                            (d.level, d.changed, d.added) = (level, changed, changed);
                        } else if d.level == 3 {
                            d.changed = d.changed.max(changed);
                            d.added = d.changed;
                        } else if level < 3 {
                            (d.level, d.changed, d.added) = (d.level.max(level), d.changed.max(changed), d.added.min(changed));
                        }
                        to
                    }
                    None => self.push_node(Node {
                        id: key.clone(),
                        title: if kind == Kind::File { v.rsplit('/').next().unwrap_or(&v).to_string() } else { cut(v.trim_start_matches("https://").trim_start_matches("http://"), 60) },
                        kind, scope: Scope::Derived, level, uses: 0, added: changed, changed, text: String::new(), path: v.clone(),
                    }),
                };
                self.push_edge(at, to, edge);
            }
        }
    }

    /// Brings a graph built for `find` up to date after the watched files changed from `old` to `new`, without reading
    /// what did not change. It follows three kinds of change: lines appended to a cluster log, a note added to a
    /// waypoint, a new waypoint. Anything else (a log that shrank, a waypoint that vanished, the use counts, a note
    /// that names a file) returns false; the caller then builds the graph again. A false return can leave the graph
    /// half updated, so the caller must drop it.
    fn update(&mut self, ctx: &Ctx, old: &[(PathBuf, u128, u64)], new: &[(PathBuf, u128, u64)]) -> bool {
        let before: HashMap<&Path, (u128, u64)> = old.iter().map(|(p, t, l)| (p.as_path(), (*t, *l))).collect();
        let after: HashMap<&Path, (u128, u64)> = new.iter().map(|(p, t, l)| (p.as_path(), (*t, *l))).collect();
        if before.keys().any(|p| !after.contains_key(p)) {
            return false;
        }
        let clusters = ctx.root.join("clusters");
        let project_map = ctx.root.join("memory").join("map.json");
        let shared_map = shared_dir(ctx).join("map.json");
        let (mut logs, mut project, mut shared) = (Vec::new(), false, false);
        for (path, t, len) in new {
            let was = before.get(path.as_path()).copied();
            if was == Some((*t, *len)) {
                continue;
            }
            if *path == project_map {
                project = true;
            } else if *path == shared_map {
                shared = true;
            } else if *path == clusters {
                // a new cluster folder: its log shows up as a log below
            } else if path.file_name().map(|n| n == "memory.log").unwrap_or(false) && path.parent().and_then(|d| d.parent()) == Some(clusters.as_path()) {
                let from = was.map(|w| w.1).unwrap_or(0);
                // a log only grows; one with the same size and a new time was written over
                if *len < from || (*len == from && was.is_some()) {
                    return false;
                }
                logs.push((path.clone(), from, *len));
            } else {
                return false;
            }
        }
        let p = patterns();
        if project && !self.update_waypoints("p", Scope::Project, &Memory::open(&ctx.root), p) {
            return false;
        }
        if shared && !self.update_waypoints("g", Scope::Global, &crate::memory::shared(ctx), p) {
            return false;
        }
        for (path, from, len) in logs {
            if len == from {
                continue;
            }
            let Some(name) = path.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().to_string()) else { return false };
            let Ok(bytes) = fs::read(&path) else { return false };
            let (from, len) = (from as usize, len as usize);
            // the part that was read before must end at a line end, or the first new line would not be a new line
            if bytes.len() < len || (from > 0 && bytes[from - 1] != b'\n') {
                return false;
            }
            let first = bytes[..from].iter().filter(|&&b| b == b'\n').count();
            let tail = String::from_utf8_lossy(&bytes[from..len]).into_owned();
            for (k, line) in tail.lines().enumerate() {
                if let Some(node) = log_node(&name, first + k, line) {
                    // A build that ran after the stamps were taken may hold this line already.
                    if self.index.contains_key(&node.id) {
                        continue;
                    }
                    let at = self.push_node(node);
                    self.total += 1;
                    self.link_new(at, p);
                }
            }
        }
        true
    }

    /// The waypoints of one memory whose notes file differs from the one the nodes were read from, and the waypoints
    /// that are new, with the child edge from their parent.
    fn update_waypoints(&mut self, prefix: &str, scope: Scope, m: &Memory, p: &Patterns) -> bool {
        let uses = read_json(&m.dir.join("uses.json"));
        let fallback = fs::metadata(m.dir.join("map.json")).and_then(|x| x.modified()).map(secs).unwrap_or_else(|_| now());
        let mut ids = vec![String::new()];
        ids.extend(m.waypoints());
        let mut seen: HashSet<String> = HashSet::new();
        for id in ids {
            let node_id = format!("{}:{}", prefix, id);
            let stamp = file_stamp(&notes_file(&m.dir, &id));
            match self.index.get(&node_id).copied() {
                Some(at) => {
                    seen.insert(node_id.clone());
                    if self.stamps.get(&node_id) == Some(&stamp) {
                        // a waypoint without a notes file takes the time of the map, as a build gives it
                        if stamp == (0, 0) && self.nodes[at].changed != fallback {
                            (self.nodes[at].changed, self.nodes[at].added) = (fallback, fallback);
                        }
                        continue;
                    }
                    let Some(fresh) = waypoint_node(m, prefix, scope, &id, &uses, fallback) else { return false };
                    // the same files and links: only the time of the derived nodes that this person's note alone names moves
                    let named = |t: &str| {
                        let mut v: Vec<String> = file_paths(p, t).into_iter().map(|x| format!("f:{}", x)).chain(urls(p, t).into_iter().map(|x| format!("u:{}", x))).collect();
                        v.sort();
                        v
                    };
                    let keys = named(&self.nodes[at].text);
                    if keys != named(&fresh.text) {
                        return false;
                    }
                    // a [[link]] that came or went changes the mention edges: build again
                    let wiki = |t: &str| {
                        let mut v: Vec<String> = p.wiki.captures_iter(t).map(|c| c[1].to_lowercase()).collect();
                        v.sort();
                        v
                    };
                    if wiki(&self.nodes[at].text) != wiki(&fresh.text) {
                        return false;
                    }
                    for key in keys {
                        if let Some(&d) = self.index.get(&key) {
                            let d = &mut self.nodes[d];
                            if d.level == 3 {
                                d.changed = d.changed.max(fresh.changed);
                                d.added = d.changed;
                            }
                        }
                    }
                    let old_text = std::mem::replace(&mut self.nodes[at].text, fresh.text.clone());
                    if let Some(ix) = self.finder.get_mut() {
                        ix.remove_text(at as u32, &old_text);
                        ix.add_text(at as u32, &fresh.text);
                    }
                    let n = &mut self.nodes[at];
                    (n.kind, n.changed, n.added) = (fresh.kind, fresh.changed, fresh.added);
                    self.stamps.insert(node_id, stamp);
                }
                None => {
                    let Some(fresh) = waypoint_node(m, prefix, scope, &id, &uses, fallback) else { continue };
                    seen.insert(node_id.clone());
                    let parent = id.rsplit_once('/').map(|(head, _)| head).unwrap_or("");
                    let parent = (!id.is_empty()).then(|| self.index.get(&format!("{}:{}", prefix, parent)).copied());
                    let at = self.push_node(fresh);
                    self.total += 1;
                    self.stamps.insert(node_id, stamp);
                    match parent {
                        Some(Some(from)) => self.push_edge(from, at, EdgeKind::Child),
                        Some(None) => return false,
                        None => {}
                    }
                    self.link_new(at, p);
                }
            }
        }
        let lead = format!("{}:", prefix);
        !self.stamps.keys().any(|k| k.starts_with(&lead) && !seen.contains(k))
    }

    fn reindex(&mut self) {
        self.index = self.nodes.iter().enumerate().map(|(i, n)| (n.id.clone(), i)).collect();
        self.adjacent = vec![Vec::new(); self.nodes.len()];
        for (e, edge) in self.edges.iter().enumerate() {
            for end in [&edge.from, &edge.to] {
                if let Some(&i) = self.index.get(end) {
                    self.adjacent[i].push(e);
                }
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&Node> {
        self.index.get(id).map(|&i| &self.nodes[i])
    }

    /// Edges in and out of a node, outgoing first, each group by edge kind and title.
    pub fn neighbours(&self, id: &str) -> Vec<Neighbour> {
        let Some(&at) = self.index.get(id) else { return Vec::new() };
        let mut out: Vec<Neighbour> = self.adjacent[at].iter().filter_map(|&e| {
            let edge = &self.edges[e];
            if edge.from == id { Some(Neighbour { id: edge.to.clone(), outgoing: true, kind: edge.kind }) }
            else if edge.to == id { Some(Neighbour { id: edge.from.clone(), outgoing: false, kind: edge.kind }) }
            else { None }
        }).collect();
        let title = |n: &Neighbour| self.get(&n.id).map(|x| x.title.to_lowercase()).unwrap_or_default();
        out.sort_by(|a, b| b.outgoing.cmp(&a.outgoing).then_with(|| (a.kind as u8).cmp(&(b.kind as u8))).then_with(|| title(a).cmp(&title(b))).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// One page of the nodes whose title, id, kind or text hold every word of the query. Newest change first, a title
    /// hit before a text hit. Returns the page and how many nodes matched in all.
    pub fn page(&self, query: &str, offset: usize, limit: usize) -> (Vec<&Node>, usize) {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut hits: Vec<(&Node, bool)> = self.nodes.iter().filter_map(|n| {
            let head = format!("{} {} {}", n.title, n.id, n.kind.name()).to_lowercase();
            if words.iter().all(|w| head.contains(w.as_str())) { return Some((n, true)); }
            let body = n.text.to_lowercase();
            if words.iter().all(|w| head.contains(w.as_str()) || body.contains(w.as_str())) { Some((n, false)) } else { None }
        }).collect();
        hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.changed.cmp(&a.0.changed)).then_with(|| a.0.id.cmp(&b.0.id)));
        let total = hits.len();
        (hits.into_iter().skip(offset).take(limit).map(|(n, _)| n).collect(), total)
    }

    pub fn stats(&self, now: u64) -> Stats {
        let mut by_kind: BTreeMap<&'static str, usize> = BTreeMap::new();
        for n in &self.nodes {
            *by_kind.entry(n.kind.name()).or_default() += 1;
        }
        let since = now.saturating_sub(7 * DAY);
        let added_7d = self.nodes.iter().filter(|n| n.added >= since && matches!(n.kind, Kind::Note | Kind::Rule | Kind::ClusterEntry)).count();
        Stats { nodes: self.nodes.len(), edges: self.edges.len(), by_kind, added_7d, truncated: self.truncated }
    }

    /// The graph without the nodes of level 3 (a person), without the edges that touch them and without the file and
    /// link nodes that only they named.
    pub fn without_person(&self) -> Graph {
        let keep = |n: &Node| n.level < 3;
        let kept: HashSet<&str> = self.nodes.iter().filter(|n| keep(n)).map(|n| n.id.as_str()).collect();
        let edges: Vec<Edge> = self.edges.iter().filter(|e| kept.contains(e.from.as_str()) && kept.contains(e.to.as_str())).cloned().collect();
        let linked: HashSet<&str> = edges.iter().flat_map(|e| [e.from.as_str(), e.to.as_str()]).collect();
        let nodes: Vec<Node> = self.nodes.iter().filter(|n| keep(n) && (n.scope != Scope::Derived || linked.contains(n.id.as_str()))).cloned().collect();
        let ids: HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        let edges: Vec<Edge> = edges.into_iter().filter(|e| ids.contains(e.from.as_str()) && ids.contains(e.to.as_str())).collect();
        let mut g = Graph { nodes, edges, total: self.total, truncated: self.truncated, ..Graph::default() };
        g.reindex();
        g
    }

    pub fn to_json(&self, now: u64) -> Value {
        let s = self.stats(now);
        json!({
            "penelope_graph": 1,
            "generated": now,
            "counts": {"nodes": s.nodes, "edges": s.edges, "by_kind": s.by_kind, "added_7d": s.added_7d},
            "truncated": self.truncated,
            "nodes": self.nodes.iter().map(|n| json!({
                "id": n.id, "title": n.title, "kind": n.kind.name(), "scope": n.scope.name(), "level": n.level, "uses": n.uses,
                "added": n.added, "changed": n.changed, "path": n.path, "text": n.text})).collect::<Vec<_>>(),
            "edges": self.edges.iter().map(|e| json!({"from": e.from, "to": e.to, "kind": e.kind.name()})).collect::<Vec<_>>(),
        })
    }

    fn finder(&self) -> &FindIndex {
        self.finder.get_or_init(|| {
            let mut ix = FindIndex::default();
            for (i, n) in self.nodes.iter().enumerate() {
                ix.add_node(i as u32, n);
            }
            ix
        })
    }

    /// The pointers for a query, best first, at most `limit`. Per query word the best place counts: the title 3, the
    /// id or path 2, a word of the text 1, a word of the text with the same first 5 letters 0.5. The score is that sum
    /// over 3 times the number of words, so 1.0 means every word is in a title. Words that only make a question
    /// (`which`, `the`, `wer`) do not count, and neither does a word that occurs nowhere in the memory. Below `FIND_THRESHOLD` nothing is returned. Level 3 nodes are left out
    /// when `person` is false. The first call builds the word lists; every call after it reads only the nodes that
    /// share a word with the query.
    pub fn find(&self, query: &str, limit: usize, person: bool) -> Vec<Pointer> {
        let lower = query.to_lowercase();
        let mut words: Vec<String> = tokens(&lower).map(String::from)
            .filter(|w| w.chars().count() > 1 && !FIND_STOP.contains(&w.as_str())).collect();
        words.dedup();
        if words.is_empty() {
            return Vec::new();
        }
        let _t = crate::timing::span("find: word index");
        let ix = self.finder();
        drop(_t);
        let _t = crate::timing::span("find: score");
        let mut sums: HashMap<u32, f64> = HashMap::new();
        let mut known = 0usize;
        for w in &words {
            // the best place of this word per node
            let mut best: HashMap<u32, f64> = HashMap::new();
            let mut put = |list: Option<&Vec<u32>>, value: f64| {
                for &i in list.map(|l| l.as_slice()).unwrap_or(&[]) {
                    let e = best.entry(i).or_insert(0.0);
                    if *e < value {
                        *e = value;
                    }
                }
            };
            put(ix.title.get(w), 3.0);
            put(ix.id.get(w), 2.0);
            put(ix.body.get(w), 1.0);
            if w.chars().count() >= 5 {
                put(ix.stem.get(&stem5(w)), 0.5);
            }
            if w.len() > 3 {
                for (i, path) in ix.path.iter().enumerate() {
                    if path.contains(w.as_str()) {
                        let e = best.entry(i as u32).or_insert(0.0);
                        if *e < 2.0 {
                            *e = 2.0;
                        }
                    }
                }
            }
            if !best.is_empty() {
                known += 1;
            }
            for (i, v) in best {
                *sums.entry(i).or_insert(0.0) += v;
            }
        }
        // A word that occurs nowhere in the memory (a synonym, a typo) cannot match any node, so it does not lower the
        // score of the words that do.
        let mut scored: Vec<(f64, &Node)> = sums.into_iter()
            .map(|(i, sum)| (sum / (3.0 * known.max(1) as f64), &self.nodes[i as usize]))
            .filter(|(score, n)| *score >= FIND_THRESHOLD && (person || n.level < 3)).collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| b.1.uses.cmp(&a.1.uses))
            .then_with(|| b.1.changed.cmp(&a.1.changed)).then_with(|| a.1.id.cmp(&b.1.id)));
        scored.into_iter().take(limit).map(|(score, n)| {
            // the line that holds most words of the query
            let line = n.text.lines().max_by_key(|l| { let l = l.to_lowercase(); words.iter().filter(|w| l.contains(w.as_str())).count() }).unwrap_or("");
            Pointer {
                id: n.id.clone(), title: n.title.clone(), line: one_line(line, 120), path: n.path.clone(), level: n.level, scope: n.scope.name(), kind: n.kind.name(),
                score: (score * 100.0).round() / 100.0,
            }
        }).collect()
    }
}

/// How a model reads the node a pointer names.
pub fn read_hint(id: &str) -> String {
    match id.split_once(':') {
        Some(("c", rest)) => format!("memory_get {}", rest),
        Some(("p", rest)) | Some(("g", rest)) if !rest.is_empty() => format!("memory_go \"{}\"", rest.replace('/', " ")),
        _ => String::new(),
    }
}

type Cached = (Vec<(PathBuf, u128, u64)>, std::time::Instant, std::sync::Arc<Graph>);

fn stamp(path: &Path) -> (PathBuf, u128, u64) {
    let m = fs::metadata(path).ok();
    let t = m.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
    (path.to_path_buf(), t, m.map(|m| m.len()).unwrap_or(0))
}

/// The files whose change makes a built graph stale: the map and the use counts of both memories (every note writes the
/// map) and every cluster log.
pub(crate) fn shared_dir(ctx: &Ctx) -> PathBuf {
    crate::memory::shared_store(ctx)
}

fn watched(ctx: &Ctx) -> Vec<(PathBuf, u128, u64)> {
    let mut out = Vec::new();
    for dir in [ctx.root.join("memory"), shared_dir(ctx)] {
        out.push(stamp(&dir.join("map.json")));
        out.push(stamp(&dir.join("uses.json")));
    }
    let clusters = ctx.root.join("clusters");
    out.push(stamp(&clusters));
    if let Ok(read) = fs::read_dir(&clusters) {
        let mut logs: Vec<PathBuf> = read.flatten().map(|e| e.path().join("memory.log")).collect();
        logs.sort();
        out.extend(logs.iter().map(|l| stamp(l)));
    }
    out
}

/// The root of every graph `cached` built from scratch. Tests count them to tell an update from a rebuild.
#[cfg(test)]
pub static FULL_BUILDS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// The graph for `ctx`. It is built again after 30 seconds. When a watched file changed before that, the graph is
/// updated in place from the change (`Graph::update`: appended log lines, a note, a new waypoint) and built again only
/// if the change is of another kind or somebody still holds the old graph. A model that calls `memory_find` several
/// times in a turn does not read every note each time, and the first find after a write costs milliseconds, not a
/// full read of the memory.
fn cache() -> &'static std::sync::Mutex<HashMap<PathBuf, Cached>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<PathBuf, Cached>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// `PENELOPE_GRAPH_LEAN=1` builds the cache entry without the cross-link pass. The startup prefetch uses it for
/// large stores; a query that needs derived file/link nodes upgrades through `upgrade`.
pub fn cached(ctx: &Ctx) -> std::sync::Arc<Graph> {
    let lean = std::env::var("PENELOPE_GRAPH_LEAN").as_deref() == Ok("1");
    cached_with(ctx, lean, true, true)
}

fn cached_with(ctx: &Ctx, lean: bool, use_snapshot: bool, write_snapshot: bool) -> std::sync::Arc<Graph> {
    use std::sync::Arc;
    let cache = cache();
    // files of the shared folder that changed become waypoints first, so the signature below sees them
    let _ = crate::sharedmem::auto_sync(ctx);
    let signature = watched(ctx);
    let snap_env = std::env::var("PENELOPE_GRAPH_SNAPSHOT").as_deref() == Ok("1");
    let load_snapshot_on = use_snapshot && snap_env;
    let snapshot_on = write_snapshot && snap_env;
    let hash = signature_hash(&signature);
    if load_snapshot_on {
        if let Ok(graph) = load_snapshot(&snapshot_path(ctx), hash) {
            if graph.lean == lean {
                let graph = Arc::new(graph);
                if let Ok(mut map) = cache.lock() {
                    map.insert(ctx.root.clone(), (signature, std::time::Instant::now(), Arc::clone(&graph)));
                }
                crate::timing::mark("graph snapshot loaded", "");
                return graph;
            }
        }
    }
    let taken = cache.lock().ok().and_then(|mut map| map.remove(&ctx.root));
    if let Some((old, at, mut graph)) = taken {
        if at.elapsed().as_secs() < 30 {
            let before = graph.nodes.len();
            let fresh = old == signature || Arc::get_mut(&mut graph).map(|g| g.update(ctx, &old, &signature)).unwrap_or(false);
            if fresh {
                let added = graph.nodes.len().saturating_sub(before);
                if added > 0 {
                    // The inbox counts the new nodes; it names no note.
                    let _ = crate::inbox::push(ctx, "memory_updated", "Memory graph updated", &format!("{} new node{}", added, if added == 1 { "" } else { "s" }), "", "memory", "");
                }
                if let Ok(mut map) = cache.lock() {
                    map.insert(ctx.root.clone(), (signature, at, Arc::clone(&graph)));
                }
                return graph;
            }
        }
    }
    #[cfg(test)]
    FULL_BUILDS.lock().unwrap().push(ctx.root.clone());
    let graph = Arc::new(if lean { Graph::build_lean(ctx) } else { Graph::build_with(ctx, &Opts::for_find()) });
    if snapshot_on {
        let _ = graph.finder();
        if let Err(e) = save_snapshot(&graph, &snapshot_path(ctx), hash) {
            crate::timing::mark("graph snapshot save failed", &e.to_string());
        } else {
            crate::timing::mark("graph snapshot saved", "");
        }
    }
    if let Ok(mut map) = cache.lock() {
        if map.len() >= 8 {
            map.clear();
        }
        map.insert(ctx.root.clone(), (signature, std::time::Instant::now(), Arc::clone(&graph)));
    }
    graph
}

/// Replace a lean cache entry with the full graph. Called only when a query names a path or URL. The snapshot is
/// bypassed here: a lean snapshot would otherwise be loaded again and the upgrade would never happen.
pub fn upgrade(ctx: &Ctx) -> std::sync::Arc<Graph> {
    let _ = cache().lock().map(|mut map| map.remove(&ctx.root));
    // Save the full graph as well, so a later cached() with LEAN=1 does not reload the old lean snapshot.
    cached_with(ctx, false, false, true)
}

/// The text of the built-in `memory_find` tool.
/// The cache entry a query must be scored against. A lean graph has no derived file/link nodes, so a query that
/// names a path or URL gets the full graph first. Every `memory_find` path goes through this function.
pub fn cached_for_query(ctx: &Ctx, query: &str) -> std::sync::Arc<Graph> {
    let graph = cached(ctx);
    if !graph.lean {
        return graph;
    }
    let lower = query.to_lowercase();
    let needs_links = lower.contains('/') || lower.contains('\\') || lower.contains("http")
        || [".md", ".rs", ".py", ".toml", ".json", ".log"].iter().any(|e| lower.contains(e));
    if needs_links { upgrade(ctx) } else { graph }
}

pub fn find_text(ctx: &Ctx, query: &str, limit: usize) -> String {
    let graph = cached_for_query(ctx, query);
    let limit = limit.clamp(1, 20);
    let pointers = graph.find(query, limit, true);
    // The stored conversations are a fourth kind of node: `session`, level 3 like the notes of the person.
    let (sessions, _) = crate::sessindex::pointer_lines(ctx, query, limit, true, pointers.len());
    if pointers.is_empty() && sessions.is_empty() {
        return format!("unknown: nothing stored about \"{}\"; note it after the session with memory_add or /note", one_line(query, 80));
    }
    let mut rows: Vec<String> = pointers.iter().enumerate().map(|(i, p)| {
        format!("{}. {} · {} · \"{}\" · {} · L{} {} · score {:.2}{}", i + 1, p.id, p.title, p.line, p.path, p.level, p.scope, p.score,
                match read_hint(&p.id) { h if h.is_empty() => String::new(), h => format!(" · read: {}", h) })
    }).collect();
    rows.extend(sessions);
    rows.join("\n")
}

// ---------------------------------------------------------------- export

fn safe_name(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        let ok = c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' || c == '.' || c == '·';
        out.push(if ok { c } else { '-' });
    }
    let out = out.trim_matches(|c: char| c == '.' || c == ' ' || c == '-').to_string();
    let out: String = out.chars().take(90).collect();
    let out = out.trim_end_matches(['.', ' ']).to_string();
    if out.is_empty() { "node".to_string() } else { out }
}

fn vault_name(n: &Node) -> String {
    let bare = n.id.split_once(':').map(|(_, r)| r).unwrap_or(&n.id);
    let rest = match n.kind {
        Kind::File | Kind::Link => n.path.replace("https://", "").replace("http://", "").replace('/', " · "),
        Kind::ClusterEntry => format!("{} {}", bare.replace(':', "-"), n.title),
        _ => if bare.is_empty() { "start".to_string() } else { bare.replace('/', " · ") },
    };
    let head = match n.kind { Kind::File => "file", Kind::Link => "link", _ => n.scope.name() };
    safe_name(&format!("{} · {}", head, rest))
}

const MARKER: &str = "penelope_node:";

/// Writes one Markdown file per node into `dir`. A file that exists and was not written by this export stays as it is.
/// Returns (written, kept).
pub fn write_vault(graph: &Graph, dir: &Path, now: u64) -> Result<(usize, usize), String> {
    fs::create_dir_all(dir).map_err(|e| format!("NOT exported. cannot create {}: {}", dir.display(), e))?;
    let dir = dir.canonicalize().map_err(|e| format!("NOT exported. {}: {}", dir.display(), e))?;
    let mut names: HashMap<String, String> = HashMap::new();
    let mut taken: HashSet<String> = HashSet::new();
    taken.insert("penelope · graph".to_lowercase());
    for n in &graph.nodes {
        let base = vault_name(n);
        let mut name = base.clone();
        let mut k = 2;
        while !taken.insert(name.to_lowercase()) {
            name = format!("{} ({})", base, k);
            k += 1;
        }
        names.insert(n.id.clone(), name);
    }
    let (mut written, mut kept) = (0, 0);
    let mut put = |name: &str, body: String| -> Result<(), String> {
        let file = dir.join(format!("{}.md", name));
        if file.parent() != Some(dir.as_path()) {
            return Err(format!("NOT exported. {} would leave {}", name, dir.display()));
        }
        if let Ok(meta) = fs::symlink_metadata(&file) {
            let ours = meta.is_file() && fs::read_to_string(&file).map(|b| b.starts_with("---\npenelope")).unwrap_or(false);
            if !ours {
                kept += 1;
                return Ok(());
            }
        }
        fs::write(&file, body).map_err(|e| format!("NOT exported. cannot write {}: {}", file.display(), e))?;
        written += 1;
        Ok(())
    };
    for n in &graph.nodes {
        let name = &names[&n.id];
        let mut body = format!("---\n{} {}\nkind: {}\nscope: {}\nlevel: {}\nuses: {}\nchanged: {}\npath: {}\n---\n\n# {}\n\n",
                               MARKER, json!(n.id), n.kind.name(), n.scope.name(), n.level, n.uses, n.changed, json!(n.path), n.title.replace('\n', " "));
        if !n.text.is_empty() {
            for line in n.text.lines() {
                body.push_str(&format!("- {}\n", line.trim()));
            }
            body.push('\n');
        } else if matches!(n.kind, Kind::File | Kind::Link) {
            body.push_str(&format!("`{}`\n\n", n.path));
        }
        let out: Vec<String> = graph.neighbours(&n.id).into_iter().filter(|x| x.outgoing).filter_map(|x| names.get(&x.id).map(|t| format!("- {}: [[{}]]", x.kind.name(), t))).collect();
        let back: Vec<String> = graph.neighbours(&n.id).into_iter().filter(|x| !x.outgoing).filter_map(|x| names.get(&x.id).map(|t| format!("- {}: [[{}]]", x.kind.name(), t))).collect();
        if !out.is_empty() {
            body.push_str(&format!("## Links\n\n{}\n\n", out.join("\n")));
        }
        if !back.is_empty() {
            body.push_str(&format!("## Linked from\n\n{}\n", back.join("\n")));
        }
        put(name, body)?;
    }
    let s = graph.stats(now);
    let kinds: Vec<String> = s.by_kind.iter().map(|(k, v)| format!("{} {}", v, k)).collect();
    put("penelope · graph", format!("---\npenelope_graph: 1\n---\n\n# Penelope graph\n\n{} nodes, {} edges ({}). {} new in the last 7 days.\n", s.nodes, s.edges, kinds.join(", "), s.added_7d))?;
    Ok((written, kept))
}

/// `penelope memory export --format json|obsidian [--include-person] PATH`.
pub fn export_cmd(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let (mut format, mut person, mut path) = (String::new(), false, None::<String>);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--format" if i + 1 < args.len() => {
                format = args[i + 1].clone();
                i += 2;
            }
            "--include-person" => {
                person = true;
                i += 1;
            }
            other if other.starts_with("--") => return Err(format!("penelope memory export: unknown option {} (known: --format json|obsidian, --include-person)", other)),
            other if path.is_none() => {
                path = Some(other.to_string());
                i += 1;
            }
            other => return Err(format!("penelope memory export: one PATH only, got a second: {}", other)),
        }
    }
    let Some(path) = path else { return Err("penelope memory export --format json|obsidian [--include-person] PATH".to_string()) };
    let now = now();
    let graph = if person {
        Graph::build(ctx)
    } else {
        // the notes of the person are not even read; the cap then counts only what the export may contain
        Graph::build_with(ctx, &Opts { person: false, ..Opts::standard() }).without_person()
    };
    let note = if person { "level 3 (person) nodes included".to_string() } else { "level 3 (person) nodes left out, add --include-person to export them".to_string() };
    match format.as_str() {
        "json" => {
            let text = serde_json::to_string_pretty(&graph.to_json(now)).unwrap_or_default();
            if path == "-" {
                return Ok(text);
            }
            let mut target = PathBuf::from(&path);
            if target.is_dir() {
                target = target.join("memory-graph.json");
            }
            if target.exists() {
                let ours = fs::read(&target).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).map(|v| v.get("penelope_graph").is_some()).unwrap_or(false);
                if !ours {
                    return Err(format!("NOT exported. {} exists and is not a Penelope graph file", target.display()));
                }
            }
            if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent).map_err(|e| format!("NOT exported. {}: {}", parent.display(), e))?;
            }
            fs::write(&target, text).map_err(|e| format!("NOT exported. cannot write {}: {}", target.display(), e))?;
            Ok(format!("{} nodes and {} edges written to {} · {}", graph.nodes.len(), graph.edges.len(), target.display(), note))
        }
        "obsidian" => {
            let (written, kept) = write_vault(&graph, Path::new(&path), now)?;
            Ok(format!("{} files written to {}{} · {}", written, path, if kept > 0 { format!(", {} existing files left as they were", kept) } else { String::new() }, note))
        }
        _ => Err("penelope memory export: --format must be json or obsidian".to_string()),
    }
}

// Fabrik-H8.4: a compact snapshot of the graph and its word lists. A fresh process reads one file instead of parsing
// 50,000 log lines and rebuilding 2.5 million word postings. The signature of the watched files is stored in the
// header, so a changed memory falls back to a normal build. The file is a cache under ctx.root, never a source of
// truth: every value in it comes from nodes that were read from the real memory.
const SNAP_MAGIC: [u8; 4] = *b"PGS1";

struct BinWriter {
    body: Vec<u8>,
    table: Vec<String>,
    seen: HashMap<String, u32>,
}

impl BinWriter {
    fn new() -> Self {
        Self { body: Vec::new(), table: Vec::new(), seen: HashMap::new() }
    }
    fn s(&mut self, s: &str) -> u32 {
        let at = match self.seen.get(s) {
            Some(&at) => at,
            None => {
                let at = self.table.len() as u32;
                self.table.push(s.to_string());
                self.seen.insert(s.to_string(), at);
                at
            }
        };
        self.u32(at);
        at
    }
    fn u8(&mut self, v: u8) {
        self.body.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.body.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.body.extend_from_slice(&v.to_le_bytes());
    }
    fn finish(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.body.len() + 8);
        out.extend_from_slice(&SNAP_MAGIC);
        out.extend_from_slice(&(self.table.len() as u32).to_le_bytes());
        for s in &self.table {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        out.extend_from_slice(&self.body);
        out
    }
}

struct BinReader<'a> {
    data: &'a [u8],
    pos: usize,
    table: Vec<String>,
}

impl<'a> BinReader<'a> {
    fn new(data: &'a [u8]) -> Result<Self, String> {
        if data.len() < 8 || data.get(..4) != Some(&SNAP_MAGIC[..]) {
            return Err("not a graph snapshot".into());
        }
        let mut r = Self { data, pos: 4, table: Vec::new() };
        let n = r.u32()? as usize;
        for _ in 0..n {
            let len = r.u32()? as usize;
            let s = r.bytes(len)?;
            r.table.push(s);
        }
        Ok(r)
    }
    fn bytes(&mut self, n: usize) -> Result<String, String> {
        let end = self.pos.checked_add(n).ok_or("snapshot overflow")?;
        let slice = self.data.get(self.pos..end).ok_or("snapshot truncated")?;
        let s = std::str::from_utf8(slice).map_err(|_| "snapshot not utf8")?.to_string();
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        let v = *self.data.get(self.pos).ok_or("snapshot truncated")?;
        self.pos += 1;
        Ok(v)
    }
    fn u32(&mut self) -> Result<u32, String> {
        let b = self.data.get(self.pos..self.pos + 4).ok_or("snapshot truncated")?;
        self.pos += 4;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64, String> {
        let b = self.data.get(self.pos..self.pos + 8).ok_or("snapshot truncated")?;
        self.pos += 8;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }
    fn s(&mut self) -> Result<String, String> {
        let at = self.u32()? as usize;
        self.table.get(at).cloned().ok_or_else(|| format!("snapshot string index {} of {} at byte {} near {:?} len {}", at, self.table.len(), self.pos, &self.data[self.pos.saturating_sub(8)..self.pos.min(self.data.len())], self.data.len()))
    }
    fn done(&self) -> bool {
        self.pos == self.data.len()
    }
}

fn kind_byte(k: Kind) -> u8 {
    match k { Kind::Note => 0, Kind::Rule => 1, Kind::ClusterEntry => 2, Kind::File => 3, Kind::Link => 4 }
}
fn kind_of(b: u8) -> Kind {
    match b { 1 => Kind::Rule, 2 => Kind::ClusterEntry, 3 => Kind::File, 4 => Kind::Link, _ => Kind::Note }
}
fn scope_byte(s: Scope) -> u8 {
    match s { Scope::Project => 0, Scope::Global => 1, Scope::Cluster => 2, Scope::Derived => 3 }
}
fn scope_of(b: u8) -> Scope {
    match b { 1 => Scope::Global, 2 => Scope::Cluster, 3 => Scope::Derived, _ => Scope::Project }
}
fn edge_byte(k: EdgeKind) -> u8 {
    match k { EdgeKind::Child => 0, EdgeKind::Mention => 1, EdgeKind::File => 2, EdgeKind::Link => 3 }
}
fn edge_of(b: u8) -> EdgeKind {
    match b { 1 => EdgeKind::Mention, 2 => EdgeKind::File, 3 => EdgeKind::Link, _ => EdgeKind::Child }
}

fn snapshot_path(ctx: &Ctx) -> PathBuf {
    ctx.root.join("graph-cache.pgs")
}

fn signature_hash(sig: &[(PathBuf, u128, u64)]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (p, t, l) in sig {
        p.hash(&mut h);
        t.hash(&mut h);
        l.hash(&mut h);
    }
    h.finish()
}

fn save_snapshot(graph: &Graph, path: &Path, sig: u64) -> std::io::Result<()> {
    let mut w = BinWriter::new();
    w.u64(sig);
    w.u32(graph.nodes.len() as u32);
    w.u32(graph.edges.len() as u32);
    w.u64(graph.total as u64);
    w.u8(graph.truncated as u8);
    w.u8(graph.lean as u8);
    for n in &graph.nodes {
        w.s(&n.id);
        w.s(&n.title);
        w.s(&n.text);
        w.s(&n.path);
        w.u8(kind_byte(n.kind));
        w.u8(scope_byte(n.scope));
        w.u8(n.level);
        w.u64(n.uses);
        w.u64(n.added);
        w.u64(n.changed);
    }
    for e in &graph.edges {
        w.s(&e.from);
        w.s(&e.to);
        w.u8(edge_byte(e.kind));
    }
    let ix = graph.finder();
    for map in [&ix.title, &ix.id, &ix.body, &ix.stem] {
        w.u32(map.len() as u32);
        for (key, list) in map {
            w.s(key);
            w.u32(list.len() as u32);
            for &v in list {
                w.u32(v);
            }
        }
    }
    w.u32(ix.path.len() as u32);
    for p in &ix.path {
        w.s(p);
    }
    let bytes = w.finish();
    fs::write(path, bytes)
}

fn load_snapshot(path: &Path, sig: u64) -> Result<Graph, String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let mut r = BinReader::new(&bytes)?;
    if r.u64()? != sig {
        return Err("snapshot signature changed".into());
    }
    let n_nodes = r.u32()? as usize;
    let n_edges = r.u32()? as usize;
    let total = r.u64()? as usize;
    let truncated = r.u8()? != 0;
    let lean = r.u8()? != 0;
    let mut nodes = Vec::with_capacity(n_nodes);
    for _ in 0..n_nodes {
        let id = r.s()?;
        let title = r.s()?;
        let text = r.s()?;
        let path = r.s()?;
        let kind = kind_of(r.u8()?);
        let scope = scope_of(r.u8()?);
        let level = r.u8()?;
        let uses = r.u64()?;
        let added = r.u64()?;
        let changed = r.u64()?;
        nodes.push(Node { id, title, kind, scope, level, uses, added, changed, text, path });
    }
    let mut edges = Vec::with_capacity(n_edges);
    for _ in 0..n_edges {
        let from = r.s()?;
        let to = r.s()?;
        let kind = edge_of(r.u8()?);
        edges.push(Edge { from, to, kind });
    }
    let mut ix = FindIndex::default();
    for map in [&mut ix.title, &mut ix.id, &mut ix.body, &mut ix.stem] {
        let n = r.u32()? as usize;
        for _ in 0..n {
            let key = r.s()?;
            let len = r.u32()? as usize;
            let mut list = Vec::with_capacity(len);
            for _ in 0..len {
                list.push(r.u32()?);
            }
            map.insert(key, list);
        }
    }
    let n_paths = r.u32()? as usize;
    for _ in 0..n_paths {
        ix.path.push(r.s()?);
    }
    if !r.done() {
        return Err("snapshot has trailing bytes".into());
    }
    let mut graph = Graph { nodes, edges, total, truncated, lean, ..Graph::default() };
    graph.reindex();
    let _ = graph.finder.set(ix);
    Ok(graph)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn fixture(tag: &str) -> (PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("penelope-graph-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["global_memory"] = json!(dir.join("global").to_string_lossy());
        (dir, ctx)
    }

    /// Project notes with cross-links, one global rule and two cluster logs.
    pub fn filled(tag: &str) -> (PathBuf, Ctx) {
        let (dir, ctx) = fixture(tag);
        let mut m = Memory::open(&ctx.root);
        m.note("rust/errors", "Use anyhow in the binary. See [[rust/build]] and src/main.rs.");
        m.note("rust/build", "cargo test --release is the fast check. Docs: https://doc.rust-lang.org/cargo/ and src/main.rs.");
        m.note("git/commits", "One change per commit. The notes in rust/errors say how to report failures.");
        m.mark_used(&["rust/errors".to_string()]);
        let mut g = crate::memory::shared(&ctx);
        g.note("rules/style", "Always write plain English. Never use em dashes.");
        let log = ctx.root.join("clusters").join("c1-1");
        fs::create_dir_all(&log).unwrap();
        let t = now();
        fs::write(log.join("memory.log"), format!(
            "{}\n{}\nnot json\n",
            json!({"t": t, "C": "c1-1", "L": 1, "text": "ENT: parser\nATT: owner\nVAL: Anna uses [[rust/errors]]\nSRC: mcp"}),
            json!({"t": t - 30 * DAY, "C": "c1-1", "L": 2, "text": "worker finished the backend in docs/PLAN.md"}))).unwrap();
        (dir, ctx)
    }

    fn edge(g: &Graph, from: &str, to: &str, kind: EdgeKind) -> bool {
        g.edges.iter().any(|e| e.from == from && e.to == to && e.kind == kind)
    }

    #[test]
    fn snapshot_round_trip_keeps_find_answers_and_rejects_a_changed_signature() {
        let (dir, ctx) = filled("snapshot");
        let g = Graph::build_with(&ctx, &Opts::for_find());
        let path = dir.join("graph-cache.pgs");
        save_snapshot(&g, &path, 42).unwrap();
        let loaded = load_snapshot(&path, 42).unwrap();
        let ids = |graph: &Graph| graph.find("rust errors", 8, true).iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&g), ids(&loaded), "the snapshot answers the same find");
        assert_eq!(g.nodes.len(), loaded.nodes.len());
        assert!(load_snapshot(&path, 43).is_err(), "a changed signature invalidates the snapshot");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lean_graph_keeps_plain_finds_and_upgrades_for_paths() {
        let (dir, ctx) = filled("lean");
        let full = Graph::build_with(&ctx, &Opts::for_find());
        let lean = Graph::build_lean(&ctx);
        assert!(lean.lean && !full.lean);
        assert!(!lean.nodes.iter().any(|n| n.kind == Kind::File || n.kind == Kind::Link));
        let ids = |g: &Graph, q: &str| g.find(q, 8, true).iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        let core = |v: Vec<String>| v.into_iter().filter(|id| !id.starts_with("f:") && !id.starts_with("u:")).collect::<Vec<_>>();
        assert_eq!(core(ids(&full, "rust errors")), core(ids(&lean, "rust errors")), "waypoint and log hits need no derived nodes");
        // The known cost of the lean build: a derived link can match a plain query. `cached_for_query` cannot see it
        // from the query alone, so H8.3 must measure whether any of the bench facts lose a hit.
        assert!(ids(&full, "rust errors").iter().any(|id| id.starts_with("u:")));
        assert!(!ids(&full, "src/main.rs").is_empty());
        assert!(ids(&lean, "src/main.rs").iter().all(|id| !id.starts_with("f:")), "no file node without the link pass");
        let upgraded = upgrade(&ctx);
        assert!(!upgraded.lean, "a path query gets the full graph");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_graph_has_nodes_of_every_kind_and_the_four_edge_kinds() {
        let (dir, ctx) = filled("build");
        let g = Graph::build(&ctx);
        let kinds = |k: Kind| g.nodes.iter().filter(|n| n.kind == k).count();
        assert_eq!(kinds(Kind::ClusterEntry), 2, "the line that is not JSON is skipped");
        assert_eq!(kinds(Kind::Rule), 1);
        assert_eq!(g.get("g:rules/style").unwrap().scope, Scope::Global);
        assert!(kinds(Kind::Note) >= 5, "rust, errors, build, git, commits: {}", kinds(Kind::Note));
        assert_eq!(kinds(Kind::File), 2, "src/main.rs once for two notes, docs/PLAN.md");
        assert_eq!(kinds(Kind::Link), 1);
        // child
        assert!(edge(&g, "p:rust", "p:rust/errors", EdgeKind::Child));
        // [[rust/build]] in errors, the id of a waypoint written in plain text, a wiki link from a cluster entry
        assert!(edge(&g, "p:rust/errors", "p:rust/build", EdgeKind::Mention));
        assert!(edge(&g, "p:git/commits", "p:rust/errors", EdgeKind::Mention));
        assert!(edge(&g, "c:c1-1:1", "p:rust/errors", EdgeKind::Mention));
        // two notes share one file node
        assert!(edge(&g, "p:rust/errors", "f:src/main.rs", EdgeKind::File) && edge(&g, "p:rust/build", "f:src/main.rs", EdgeKind::File));
        assert!(edge(&g, "c:c1-1:2", "f:docs/PLAN.md", EdgeKind::File));
        assert!(edge(&g, "p:rust/build", "u:https://doc.rust-lang.org/cargo/", EdgeKind::Link));
        assert_eq!(g.get("p:rust/errors").unwrap().uses, 1);
        assert_eq!(g.get("c:c1-1:1").unwrap().title, "parser");
        assert_eq!(g.get("c:c1-1:1").unwrap().level, 1);
        let n = g.neighbours("f:src/main.rs");
        assert_eq!(n.len(), 2);
        assert!(n.iter().all(|x| !x.outgoing));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn counts_growth_and_the_cap() {
        let (dir, ctx) = filled("stats");
        let g = Graph::build(&ctx);
        let s = g.stats(now());
        assert_eq!(s.nodes, g.nodes.len());
        assert_eq!(s.by_kind["cluster-entry"], 2);
        // the new entry and the waypoints written today count, the entry of 30 days ago does not
        assert!(g.nodes.iter().any(|n| n.id == "c:c1-1:2" && n.added < now() - 7 * DAY));
        assert_eq!(s.added_7d, g.nodes.iter().filter(|n| matches!(n.kind, Kind::Note | Kind::Rule | Kind::ClusterEntry)).count() - 1);
        assert!(!s.truncated);
        let small = Graph::build_with(&ctx, &Opts { max_nodes: 4, log_tail: LOG_TAIL, mentions: true, person: true, now: now() });
        assert!(small.truncated && small.total > 4);
        assert!(small.nodes.iter().filter(|n| n.scope != Scope::Derived).count() <= 4);
        let known: HashSet<&str> = small.nodes.iter().map(|n| n.id.as_str()).collect();
        assert!(small.edges.iter().all(|e| known.contains(e.from.as_str()) && known.contains(e.to.as_str())), "no edge points at a cut node");
        let (page, total) = g.page("", 3, 4);
        assert_eq!(page.len(), 4);
        assert_eq!(total, g.nodes.len());
        let (hits, found) = g.page("anyhow", 0, 10);
        assert_eq!((hits.len(), found), (1, 1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_export_has_nodes_and_edges_and_leaves_the_person_out() {
        let (dir, ctx) = filled("json");
        let out = dir.join("out").join("graph.json");
        let report = export_cmd(&ctx, &["--format".into(), "json".into(), out.to_string_lossy().to_string()]).unwrap();
        assert!(report.contains("--include-person"), "{}", report);
        let v: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(v["penelope_graph"], 1);
        let nodes = v["nodes"].as_array().unwrap();
        assert!(nodes.iter().all(|n| n["level"].as_u64().unwrap() < 3), "no person node by default");
        assert!(nodes.iter().any(|n| n["id"] == "c:c1-1:1") && nodes.iter().any(|n| n["id"] == "f:docs/PLAN.md"));
        assert!(!nodes.iter().any(|n| n["id"] == "f:src/main.rs"), "a file that only person nodes name goes with them");
        for key in ["id", "title", "kind", "scope", "level", "uses", "added", "changed", "path", "text"] {
            assert!(nodes[0].get(key).is_some(), "{}", key);
        }
        let ids: HashSet<&str> = nodes.iter().map(|n| n["id"].as_str().unwrap()).collect();
        assert!(v["edges"].as_array().unwrap().iter().all(|e| ids.contains(e["from"].as_str().unwrap()) && ids.contains(e["to"].as_str().unwrap())));
        assert_eq!(v["counts"]["nodes"].as_u64().unwrap() as usize, nodes.len());
        // with the flag the notes come along
        let all = dir.join("all.json");
        export_cmd(&ctx, &["--format".into(), "json".into(), "--include-person".into(), all.to_string_lossy().to_string()]).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&all).unwrap()).unwrap();
        assert!(v["nodes"].as_array().unwrap().iter().any(|n| n["id"] == "p:rust/errors" && n["level"] == 3));
        // a file that is not a graph file is not overwritten
        let other = dir.join("notes.json");
        fs::write(&other, "{\"mine\": true}").unwrap();
        assert!(export_cmd(&ctx, &["--format".into(), "json".into(), other.to_string_lossy().to_string()]).is_err());
        assert_eq!(fs::read_to_string(&other).unwrap(), "{\"mine\": true}");
        assert!(export_cmd(&ctx, &["--format".into(), "xml".into(), "x".into()]).is_err());
        assert!(export_cmd(&ctx, &["--format".into(), "json".into(), "--oops".into(), "x".into()]).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn obsidian_export_stays_inside_the_path() {
        let (dir, ctx) = filled("vault");
        let mut m = Memory::open(&ctx.root);
        m.note("../../evil", "escape attempt with [[rust/errors]]");
        m.note("a/b", "name that is a path: ../../outside.md");
        let vault = dir.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("mine.md"), "my own file").unwrap();
        fs::write(vault.join("project · rust · errors.md"), "not written by Penelope").unwrap();
        let outside = dir.join("outside.md");
        fs::write(&outside, "keep").unwrap();
        let report = export_cmd(&ctx, &["--format".into(), "obsidian".into(), "--include-person".into(), vault.to_string_lossy().to_string()]).unwrap();
        assert!(report.contains("left as they were"), "{}", report);
        assert_eq!(fs::read_to_string(vault.join("mine.md")).unwrap(), "my own file");
        assert_eq!(fs::read_to_string(vault.join("project · rust · errors.md")).unwrap(), "not written by Penelope");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        // every file written lies directly in the vault; nothing else appeared next to it
        let mut around: Vec<String> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        around.sort();
        assert!(!around.iter().any(|n| n.contains("evil")), "{:?}", around);
        for e in fs::read_dir(&vault).unwrap().flatten() {
            assert!(e.path().is_file(), "{}", e.path().display());
        }
        let build = fs::read_to_string(vault.join("project · rust · build.md")).unwrap();
        assert!(build.starts_with("---\npenelope_node: \"p:rust/build\"") && build.contains("[[file · src · main.rs]]"), "{}", build);
        let errors_links = fs::read_to_string(vault.join("project · rust · build.md")).unwrap();
        assert!(errors_links.contains("## Linked from") && errors_links.contains("[[project · rust · errors]]"), "{}", errors_links);
        assert!(vault.join("penelope · graph.md").exists());
        // the default export has no person node file
        let plain = dir.join("plain");
        export_cmd(&ctx, &["--format".into(), "obsidian".into(), plain.to_string_lossy().to_string()]).unwrap();
        assert!(!plain.join("project · rust · errors.md").exists());
        assert!(plain.join("cluster · c1-1-1 parser.md").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_cache_follows_the_files_and_derived_nodes_keep_the_level_of_their_sources() {
        let (dir, ctx) = filled("cache");
        let a = cached(&ctx);
        assert!(std::sync::Arc::ptr_eq(&a, &cached(&ctx)), "no change: the same graph");
        let mut m = Memory::open(&ctx.root);
        m.note("work/clients", "contract at ~/clients/x.pdf and docs/PLAN.md");
        let b = cached(&ctx);
        assert!(!std::sync::Arc::ptr_eq(&a, &b), "a note changed the map");
        // a file only a person's note names has level 3 and is not pointed at without the person flag
        let pdf = b.get("f:~/clients/x.pdf").unwrap();
        assert_eq!(pdf.level, 3);
        assert!(b.find("x.pdf", 5, false).is_empty());
        assert_eq!(b.find("x.pdf", 5, true)[0].id, "f:~/clients/x.pdf");
        assert!(!b.without_person().nodes.iter().any(|n| n.id == "f:~/clients/x.pdf"));
        // a file a person's note and a cluster entry both name keeps the entry's level and its time, not the note's
        let plan = b.get("f:docs/PLAN.md").unwrap();
        assert_eq!(plan.level, 2);
        assert_eq!(plan.changed, b.get("c:c1-1:2").unwrap().changed);
        assert!(b.find("PLAN.md", 5, false).iter().any(|p| p.id == "f:docs/PLAN.md"));
        // a log line without L is a person's until proven otherwise
        let log = ctx.root.join("clusters").join("c1-1").join("memory.log");
        let mut text = fs::read_to_string(&log).unwrap();
        text.push_str(&format!("{}\n", json!({"t": now(), "C": "c1-1", "text": "ENT: secret\nVAL: no level here"})));
        fs::write(&log, text).unwrap();
        let c = cached(&ctx);
        assert_eq!(c.get("c:c1-1:4").unwrap().level, 3);
        assert!(c.find("secret", 5, false).is_empty());
        assert!(!c.without_person().nodes.iter().any(|n| n.id == "c:c1-1:4"));
        let _ = fs::remove_dir_all(&dir);
    }


    fn full_builds(ctx: &Ctx) -> usize {
        FULL_BUILDS.lock().unwrap().iter().filter(|r| **r == ctx.root).count()
    }

    /// The warm graph and one built from scratch hold the same nodes, edges and answers.
    fn assert_same(warm: &Graph, ctx: &Ctx) {
        let fresh = Graph::build_with(ctx, &Opts::for_find());
        let key = |g: &Graph| {
            let mut v: Vec<String> = g.nodes.iter().map(|n| format!("{}|{}|{:?}|{:?}|{}|{}|{}|{}|{}|{}", n.id, n.title, n.kind, n.scope, n.level, n.uses, n.added, n.changed, n.text, n.path)).collect();
            v.sort();
            v
        };
        assert_eq!(key(warm), key(&fresh), "nodes");
        let edges = |g: &Graph| {
            let mut v: Vec<String> = g.edges.iter().map(|e| format!("{}>{}:{}", e.from, e.to, e.kind.name())).collect();
            v.sort();
            v
        };
        assert_eq!(edges(warm), edges(&fresh), "edges");
        assert_eq!(warm.total, fresh.total);
        for q in ["parser owner", "anyhow binary", "docs/PLAN.md", "lineaddedlater", "noteaddedlater", "x.pdf", "errors", "newbranch", "gone"] {
            for person in [false, true] {
                let ids = |g: &Graph| g.find(q, 20, person).into_iter().map(|p| format!("{} {}", p.id, p.score)).collect::<Vec<_>>();
                assert_eq!(ids(warm), ids(&fresh), "find {:?} person {}", q, person);
            }
        }
    }

    fn append_log(ctx: &Ctx, lines: &[Value]) {
        use std::io::Write;
        let log = ctx.root.join("clusters").join("c1-1").join("memory.log");
        let mut f = fs::OpenOptions::new().append(true).open(log).unwrap();
        for l in lines {
            writeln!(f, "{}", l).unwrap();
        }
    }

    #[test]
    fn a_line_written_during_a_build_is_not_counted_twice() {
        let (dir, ctx) = filled("zzdup");
        let old = watched(&ctx);
        append_log(&ctx, &[json!({"t": now(), "C": "c1-1", "L": 1, "text": "ENT: duringbuild\nVAL: one line"})]);
        let mut g = Graph::build_with(&ctx, &Opts::for_find());
        let total = g.total;
        assert!(g.update(&ctx, &old, &watched(&ctx)));
        assert_eq!(g.nodes.iter().filter(|n| n.id == "c:c1-1:4").count(), 1);
        assert_eq!(g.total, total);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_line_added_to_a_warm_graph_is_found_without_a_rebuild() {
        let (dir, ctx) = filled("warm-log");
        let _ = cached(&ctx).find("parser", 5, true); // builds the word lists
        let builds = full_builds(&ctx);
        let t = now();
        append_log(&ctx, &[
            json!({"t": t, "C": "c1-1", "L": 1, "text": "ENT: lineaddedlater\nATT: owner\nVAL: see docs/PLAN.md and https://example.org/a"}),
            json!({"t": t + 1, "C": "c1-1", "L": 3, "text": "ENT: secret\nVAL: person only, names ~/clients/x.pdf"}),
            json!({"t": t + 2, "C": "c1-1", "L": 1, "text": "ENT: other\nVAL: names ~/clients/x.pdf too"}),
        ]);
        let g = cached(&ctx);
        assert_eq!(full_builds(&ctx), builds, "an appended line updates the graph");
        assert_eq!(g.find("lineaddedlater", 5, false)[0].id, "c:c1-1:4");
        assert_eq!(g.get("f:docs/PLAN.md").unwrap().level, 2, "the level 2 line before keeps the highest level");
        assert_eq!(g.get("f:~/clients/x.pdf").unwrap().level, 1, "a file a person's line and an agent line name has the agent's level");
        assert!(g.find("secret", 5, false).is_empty() && !g.find("secret", 5, true).is_empty());
        assert_same(&g, &ctx);
        drop(g);
        // a second append and a log of a new cluster
        append_log(&ctx, &[json!({"t": t + 3, "C": "c1-1", "L": 1, "text": "ENT: again\nVAL: one more"})]);
        let second = ctx.root.join("clusters").join("c2-1");
        fs::create_dir_all(&second).unwrap();
        fs::write(second.join("memory.log"), format!("{}\n", json!({"t": t, "C": "c2-1", "L": 1, "text": "ENT: newcluster\nVAL: first line"}))).unwrap();
        let g = cached(&ctx);
        assert_eq!(full_builds(&ctx), builds, "a new log is read from its start");
        assert!(g.get("c:c2-1:1").is_some() && g.get("c:c1-1:5").is_some());
        assert_same(&g, &ctx);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_torn_or_rewritten_log_makes_a_rebuild_and_the_answer_stays_right() {
        let (dir, ctx) = filled("warm-torn");
        drop(cached(&ctx));
        let log = ctx.root.join("clusters").join("c1-1").join("memory.log");
        let builds = full_builds(&ctx);
        // half a line at the end of the file, then the rest of it and a new line
        let mut text = fs::read_to_string(&log).unwrap();
        text.push_str("{\"t\": 1, \"L\": 1, \"te");
        fs::write(&log, &text).unwrap();
        drop(cached(&ctx));
        text.push_str("xt\": \"ENT: lineaddedlater\"}\n");
        fs::write(&log, &text).unwrap();
        let g = cached(&ctx);
        assert!(full_builds(&ctx) > builds, "the old end was no line end");
        assert_same(&g, &ctx);
        drop(g);
        // a log that shrank
        let builds = full_builds(&ctx);
        fs::write(&log, "").unwrap();
        let g = cached(&ctx);
        assert!(full_builds(&ctx) > builds);
        assert!(g.nodes.iter().all(|n| n.kind != Kind::ClusterEntry));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_note_added_to_a_warm_graph_is_found_without_a_rebuild() {
        let (dir, ctx) = filled("warm-note");
        let _ = cached(&ctx).find("parser", 5, true);
        let builds = full_builds(&ctx);
        let mut m = Memory::open(&ctx.root);
        m.note("rust/errors", "noteaddedlater uses thiserror in libraries");
        m.note("newbranch/leaf", "a new waypoint below a new branch");
        let g = cached(&ctx);
        assert_eq!(full_builds(&ctx), builds, "a note and a new waypoint update the graph");
        assert_eq!(g.find("noteaddedlater", 5, true)[0].id, "p:rust/errors");
        assert!(g.find("noteaddedlater", 5, false).is_empty(), "a note is level 3");
        assert_eq!(g.find("anyhow binary", 5, true)[0].id, "p:rust/errors", "the old line of the note is still found");
        assert!(edge(&g, "p:newbranch", "p:newbranch/leaf", EdgeKind::Child) && edge(&g, "p:", "p:newbranch", EdgeKind::Child));
        assert_same(&g, &ctx);
        drop(g);
        // a note that is rewritten without a line loses the words of that line
        let file = ctx.root.join("memory").join("notes").join("rust__errors.md");
        let text = fs::read_to_string(&file).unwrap().replace("- noteaddedlater uses thiserror in libraries\n", "");
        fs::write(&file, text).unwrap();
        let mut m = Memory::open(&ctx.root);
        m.note("rust/errors", "gone from the graph soon");
        let g = cached(&ctx);
        assert_eq!(full_builds(&ctx), builds);
        assert!(g.find("noteaddedlater", 5, true).is_empty() && g.find("thiserror", 5, true).is_empty());
        assert_same(&g, &ctx);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 500 notes on disk: a process that starts fresh finds a note it never saw, a warm find is fast, and one note
    /// added to the warm graph is an update, not a rebuild. The numbers are printed for the report (debug build).
    #[test]
    fn five_hundred_notes_are_found_after_a_restart_and_the_warm_find_is_fast() {
        let (dir, ctx) = fixture("scale");
        let mut m = Memory::open(&ctx.root);
        let started = std::time::Instant::now();
        for i in 0..500 {
            m.note(&format!("topic{}/item{}", i % 30, i), &format!("decision {} about module{} uses pattern{} for retries", i, i % 97, i % 13));
        }
        let wrote = started.elapsed();
        m.note("special/needle", "the unique zebracrossing rule for the router");
        drop(m);
        // a restart: nothing is cached, everything comes from the files
        let started = std::time::Instant::now();
        let cold = Graph::build_with(&ctx, &Opts::for_find());
        let cold_ms = started.elapsed();
        assert!(cold.nodes.len() >= 500, "{}", cold.nodes.len());
        assert_eq!(cold.find("zebracrossing router", 3, true)[0].id, "p:special/needle");
        let first = std::time::Instant::now();
        let g = cached(&ctx);
        let first_ms = first.elapsed();
        let warm = std::time::Instant::now();
        let hit = g.find("zebracrossing", 3, true);
        let warm_ms = warm.elapsed();
        assert_eq!(hit[0].id, "p:special/needle");
        drop(g);
        let mut m = Memory::open(&ctx.root);
        let builds = full_builds(&ctx);
        m.note("special/second", "another quokka remark");
        let upd = std::time::Instant::now();
        let g = cached(&ctx);
        let upd_ms = upd.elapsed();
        assert_eq!(g.find("quokka", 3, true)[0].id, "p:special/second");
        assert_eq!(full_builds(&ctx), builds, "one note must not rebuild 500");
        eprintln!("scale: write 500 notes {:?}, cold build {:?}, first cached() {:?}, warm find {:?}, update after 1 note {:?}", wrote, cold_ms, first_ms, warm_ms, upd_ms);
        assert!(cold_ms.as_secs() < 10 && warm_ms.as_millis() < 100 && upd_ms.as_secs() < 3, "too slow");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_note_that_names_a_new_file_or_a_removed_waypoint_makes_a_rebuild() {
        let (dir, ctx) = filled("warm-file");
        drop(cached(&ctx));
        let builds = full_builds(&ctx);
        let mut m = Memory::open(&ctx.root);
        // the note names a file it did not name before: a new edge, so the graph is built again
        m.note("rust/errors", "also see docs/PLAN.md");
        let g = cached(&ctx);
        assert!(full_builds(&ctx) > builds, "a changed note that names a new file is rebuilt");
        assert_same(&g, &ctx);
        drop(g);
        // a new waypoint that names a new file is still an update
        let builds = full_builds(&ctx);
        let mut m = Memory::open(&ctx.root);
        m.note("fresh/leaf", "the contract is in ~/clients/x.pdf");
        let g = cached(&ctx);
        assert_eq!(full_builds(&ctx), builds);
        assert_eq!(g.get("f:~/clients/x.pdf").unwrap().level, 3);
        assert_same(&g, &ctx);
        drop(g);
        // a waypoint that vanished
        let builds = full_builds(&ctx);
        let file = ctx.root.join("memory").join("notes").join("fresh__leaf.md");
        let map_file = ctx.root.join("memory").join("map.json");
        let mut map: Value = serde_json::from_str(&fs::read_to_string(&map_file).unwrap()).unwrap();
        map.as_object_mut().unwrap().remove("fresh/leaf");
        map["fresh"]["children"] = json!([]);
        fs::write(&map_file, serde_json::to_string(&map).unwrap()).unwrap();
        let _ = fs::remove_file(file);
        let g = cached(&ctx);
        assert!(full_builds(&ctx) > builds);
        assert!(g.get("p:fresh/leaf").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_graph_somebody_still_holds_is_not_changed_under_them() {
        let (dir, ctx) = filled("warm-held");
        let held = cached(&ctx);
        let before = held.nodes.len();
        append_log(&ctx, &[json!({"t": now(), "C": "c1-1", "L": 1, "text": "ENT: lineaddedlater\nVAL: v"})]);
        let g = cached(&ctx);
        assert_eq!(held.nodes.len(), before, "the held graph stays as it was");
        assert!(g.get("c:c1-1:4").is_some());
        assert_same(&g, &ctx);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_export_refuses_a_binary_file() {
        let (dir, ctx) = filled("binary");
        let file = dir.join("data.json");
        fs::write(&file, [0xffu8, 0xfe, 0x00, 0x01, 0x80]).unwrap();
        assert!(export_cmd(&ctx, &["--format".into(), "json".into(), file.to_string_lossy().to_string()]).is_err());
        assert_eq!(fs::read(&file).unwrap(), vec![0xffu8, 0xfe, 0x00, 0x01, 0x80]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_returns_pointers_and_the_unknown_answer() {
        let (dir, ctx) = filled("find");
        let g = Graph::build(&ctx);
        let hits = g.find("anyhow errors", 5, true);
        assert_eq!(hits[0].id, "p:rust/errors");
        assert!(hits[0].line.contains("anyhow") && hits[0].score > 0.5 && hits[0].level == 3, "{} {}", hits[0].line, hits[0].score);
        assert!(hits[0].path.ends_with("rust__errors.md"), "{}", hits[0].path);
        assert!(hits.len() <= 5);
        assert!(g.find("anyhow errors", 5, false).iter().all(|p| p.level < 3));
        assert!(g.find("owner Anna", 5, false).iter().any(|p| p.id == "c:c1-1:1"));
        assert!(g.find("quantum chromodynamics", 5, true).is_empty());
        let text = find_text(&ctx, "anyhow errors", 3);
        assert!(text.starts_with("1. p:rust/errors · errors · ") && text.contains("score ") && text.contains("memory_go \"rust errors\""), "{}", text);
        assert!(text.lines().count() <= 3);
        assert_eq!(find_text(&ctx, "quantum chromodynamics", 3),
                   "unknown: nothing stored about \"quantum chromodynamics\"; note it after the session with memory_add or /note");
        assert!(find_text(&ctx, "   ", 3).starts_with("unknown:"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_paths_and_urls_are_found_without_noise() {
        let p = Patterns::new();
        let found = file_paths(&p, "see src/tui/mod.rs, `Cargo.toml`, v1.2 and e.g. nothing. Also ./docs/A.md and https://x.org/a/b.html.");
        assert_eq!(found, vec!["src/tui/mod.rs", "Cargo.toml", "docs/A.md"]);
        assert_eq!(urls(&p, "go (https://x.org/a/b.html). Then http://y.io."), vec!["https://x.org/a/b.html", "http://y.io"]);
    }

    #[test]
    fn new_nodes_in_a_warm_graph_go_to_the_inbox_as_a_count_and_never_as_text() {
        let (dir, ctx) = filled("inbox-new");
        let _ = cached(&ctx);
        assert!(crate::inbox::list(&ctx, false, None, 10).is_empty(), "the first build is no update");
        append_log(&ctx, &[
            json!({"t": now(), "C": "c1-1", "L": 1, "text": "ENT: brandnewone\nATT: owner\nVAL: see docs/NEW.md"}),
            json!({"t": now() + 1, "C": "c1-1", "L": 1, "text": "ENT: brandnewtwo\nVAL: more"}),
        ]);
        let _ = cached(&ctx);
        let events = crate::inbox::list(&ctx, false, None, 10);
        assert_eq!(events.len(), 1, "{:?}", events);
        assert_eq!(events[0]["kind"], "memory_updated");
        let text = events[0]["text"].as_str().unwrap();
        assert!(text.ends_with("new nodes") && text.chars().next().unwrap().is_ascii_digit() && !text.contains("brandnew"), "{}", text);
        let _ = cached(&ctx);
        assert_eq!(crate::inbox::list(&ctx, false, None, 10).len(), 1, "no change, no second line");
        let _ = fs::remove_dir_all(&dir);
    }

    fn blob_ctx(name: &str) -> (PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("penelope-blob-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        (dir, ctx)
    }

    fn rec(ctx: &Ctx, outcome: Outcome) -> BlobTriple {
        record_blob_reflection(ctx, "reviewer", "cargo test fail", "missing fixture", "run fixture check", outcome).unwrap()
    }

    #[test]
    fn blob_reflections_isolate_namespaces_and_auto_promote_to_shared() {
        let (dir, ctx) = blob_ctx("graph");
        let t1 = rec(&ctx, Outcome::Passed);
        assert_eq!(t1.scope, "blob:reviewer");
        assert_eq!(t1.uses, 1);
        assert!(blob_top_k(&ctx, "coder", "cargo fixture", 5).is_empty(), "unpromoted node stays isolated");
        assert_eq!(blob_top_k(&ctx, "reviewer", "cargo fixture", 5).len(), 1);

        rec(&ctx, Outcome::Passed);
        let t3 = rec(&ctx, Outcome::Passed);
        assert_eq!(t3.passes, 3);
        assert!(t3.utility >= 0.80, "utility {}", t3.utility);
        assert_eq!(t3.scope, "shared", "three real passes promote");

        let shared_for_coder = blob_top_k(&ctx, "coder", "cargo fixture", 5);
        assert_eq!(shared_for_coder.len(), 1);
        assert_eq!(shared_for_coder[0].scope, "shared");

        let g = Graph::build(&ctx);
        assert!(g.nodes.iter().any(|n| n.id.starts_with("blob:") && n.text.contains("run fixture check")));

        let down = rec(&ctx, Outcome::Failed);
        assert_eq!(down.scope, "blob:reviewer", "a later failure demotes");
        assert!(blob_top_k(&ctx, "coder", "cargo fixture", 5).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_and_unknown_outcomes_never_promote() {
        for outcome in [Outcome::Failed, Outcome::Unknown] {
            let (dir, ctx) = blob_ctx(&format!("never-{:?}", outcome));
            let first = rec(&ctx, outcome);
            rec(&ctx, outcome);
            let third = rec(&ctx, outcome);
            assert_eq!(third.scope, "blob:reviewer");
            assert!(third.utility <= first.utility, "{}", third.utility);
            assert!(blob_top_k(&ctx, "coder", "cargo fixture", 5).is_empty());
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn signals_come_from_the_harness_and_never_from_words() {
        let run = |c: &str, o: &str| signal_of("run", &json!({"command": c}), o, true).map(|s| s.outcome);
        assert_eq!(run("cargo test -p x < /dev/null", "exit code 0\nok"), Some(Outcome::Passed));
        assert_eq!(run("cd a && env -u PENELOPE_HOME cargo test 2>&1", "exit code 101. 9 lines"), Some(Outcome::Failed));
        assert_eq!(run("echo all tests pass", "exit code 0\nall tests pass"), None);
        assert_eq!(run("cargo test | tail -5", "exit code 0\n"), None);
        assert_eq!(run("cargo test", "NOT called. refused"), None);
        assert_eq!(signal_of("read", &json!({}), "all tests pass", true), None);
        let edit = "done\ntest_command `cargo test`: tests FAILED on attempt 1 of 3.\nexit code 101.";
        assert_eq!(signal_of("edit", &json!({}), edit, true).unwrap().outcome, Outcome::Failed);
        assert_eq!(signal_of("check", &json!({"claim": "c"}), "PASS — fixed rules: found no word", true), None);
        assert_eq!(signal_of("pr_merge", &json!({}), "merged 12 (squash)", true).unwrap().outcome, Outcome::Passed);

        // An answer saying "all tests pass" without a test run brings no signal: Unknown, nothing stored.
        let (dir, ctx) = blob_ctx("words");
        record_outcome_reflection(&ctx, "ann", "fix it", &[]);
        assert!(load_blob_reflections(&ctx).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn blob_top_k_keeps_a_minimum_score_and_a_token_cap() {
        let (dir, ctx) = blob_ctx("cap");
        for _ in 0..1 {
            record_blob_reflection(&ctx, "ann", "weak node", "unknown", "nothing", Outcome::Unknown).unwrap();
        }
        assert!(blob_top_k(&ctx, "ann", "zzz", 5).is_empty(), "below the minimum");
        for i in 0..50 {
            let long = "word ".repeat(30);
            record_blob_reflection(&ctx, "ann", &format!("{} {}", i, long), &long, &long[..60], Outcome::Passed).unwrap();
        }
        let got = blob_top_k(&ctx, "ann", "word", 20);
        let mut text = "Learned reflections (Master Graph):\n".to_string();
        for t in &got {
            text.push_str(&format!("- [{}] {}: {} -> {}\n", t.scope, t.trigger, t.cause, t.rule));
        }
        assert!(!got.is_empty() && crate::clusters::estimate_tokens(&text) <= 260, "{}", text);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_store_file_loads_and_its_promoted_nodes_wait_for_a_signal() {
        let (dir, ctx) = blob_ctx("old");
        fs::create_dir_all(ctx.root.join("memory")).unwrap();
        fs::write(blob_reflections_path(&ctx), r#"[{"trigger":"cargo old","cause":"c","rule":"r","uses":5,"utility":1.0,"scope":"shared","updated_at":1}]"#).unwrap();
        assert_eq!(load_blob_reflections(&ctx).len(), 1);
        assert!(blob_top_k(&ctx, "coder", "cargo old", 5).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Episodic Blob self-reflection triple stored in the Master Knowledge Graph (§8.2).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BlobTriple {
    pub trigger: String,
    pub cause: String,
    pub rule: String,
    pub uses: u32,
    pub utility: f64,
    pub scope: String,
    pub updated_at: u64,
    /// Real passes and fails the harness saw. A file of an older build has none.
    #[serde(default)]
    pub passes: u32,
    #[serde(default)]
    pub fails: u32,
    /// The blob that wrote the node first, so a demoted shared node goes back to it.
    #[serde(default)]
    pub owner: String,
}

/// How a piece of work ended. `Passed` and `Failed` come only from signals the harness observed itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    Unknown,
}

/// One observed signal: what was checked (command, merge, check) and how it ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Signal {
    pub what: String,
    pub outcome: Outcome,
}

/// True when the exit code of this shell line is the exit code of a test run. A pipe, `;`, `||` or a background `&`
/// can hide a failing test, so such a line is no signal.
fn is_test_command(command: &str) -> bool {
    let c = command.trim().replace("2>&1", "").replace("&&", "\u{1}");
    if c.contains(['|', ';', '\n', '&', '`']) || c.contains("$(") || c.contains("--no-run") || c.contains("--help") {
        return false;
    }
    c.split('\u{1}').any(|part| {
        let w: Vec<&str> = part.split_whitespace().skip_while(|w| w.contains('=') || matches!(*w, "env" | "timeout" | "-u") || w.parse::<u32>().is_ok() || w.starts_with("PENELOPE_") || w.starts_with("LAERTES_")).collect();
        match (w.first().copied(), w.get(1).copied(), w.get(2).copied()) {
            (Some("cargo"), Some("test" | "nextest"), _) => true,
            (Some("node"), Some("--test"), _) => true,
            (Some("npm" | "pnpm" | "yarn"), Some("test"), _) => true,
            (Some("npm" | "pnpm" | "yarn"), Some("run"), Some(t)) => t.starts_with("test"),
            (Some("go" | "make"), Some("test"), _) => true,
            (Some("make"), Some("check"), _) => true,
            (Some("pytest"), _, _) => true,
            (Some("python" | "python3"), Some("-m"), Some("pytest" | "unittest")) => true,
            _ => false,
        }
    })
}

fn short(text: &str, n: usize) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(n).collect()
}

/// The exit code of a test or check that ran right after a change, from the first line the harness wrote.
fn first_line_check(output: &str) -> Option<i32> {
    let code = output.lines().next()?.split_once("; then checked, exit code ")?.1;
    code.split(|c: char| !c.is_ascii_digit() && c != '-').next()?.parse().ok()
}

/// The real signal of one finished tool call, or None. It reads only what the harness wrote into the result (exit code,
/// test note after an edit, merge line, check verdict), never words of the answer of a model.
pub fn signal_of(tool: &str, args: &serde_json::Value, output: &str, ok: bool) -> Option<Signal> {
    let tool = crate::backend::short_name(tool);
    let out = output.trim_start();
    let (what, passed) = match tool.as_str() {
        "run" => {
            let command = args["command"].as_str()?;
            if !is_test_command(command) {
                return None;
            }
            let code: i32 = out.strip_prefix("exit code ")?.split(|c: char| !c.is_ascii_digit() && c != '-').next()?.parse().ok()?;
            // Not started, not found, not executable or killed: no statement about the work.
            if code < 0 || code >= 126 {
                return None;
            }
            (format!("`{}`", short(command, 120)), code == 0)
        }
        // The check that came with the change (`then`).
        "write" | "edit" | "multi_edit" if first_line_check(output).is_some() => {
            let command = args["then"].as_str().filter(|c| !c.is_empty()).unwrap_or("the check of the change");
            (format!("`{}`", short(command, 120)), first_line_check(output) == Some(0))
        }
        "write" | "edit" | "multi_edit" => {
            let rest = &output[output.rfind("\ntest_command `")? + "\ntest_command `".len()..];
            let (head, tail) = rest.split_once('\n')?;
            let (command, verdict) = head.rsplit_once("`: ")?;
            if !tail.starts_with("exit code ") {
                return None;
            }
            let passed = if verdict.starts_with("tests passed") {
                true
            } else if verdict.starts_with("tests FAILED") {
                false
            } else {
                return None;
            };
            (format!("`{}`", short(command, 120)), passed)
        }
        "pr_merge" if ok && out.starts_with("merged ") => ("pull request merge".to_string(), true),
        "verify_fix" => {
            let what = format!("verify_fix `{}`", short(args["test"].as_str().or(args["command"].as_str()).unwrap_or(""), 100));
            if out.starts_with("CHECK PASSED") {
                (what, true)
            } else if out.starts_with("CHECK FAILED") && !out.starts_with("CHECK FAILED: env_error") {
                (what, false)
            } else {
                return None;
            }
        }
        "check" => {
            // Without a judge the tool answers by fixed word rules: that is no verdict.
            if out.contains("fixed rules") {
                return None;
            }
            let what = format!("check: {}", short(args["claim"].as_str().unwrap_or(""), 100));
            if out.starts_with("PASS") {
                (what, true)
            } else if out.starts_with("FAIL") {
                (what, false)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(Signal { what, outcome: if passed { Outcome::Passed } else { Outcome::Failed } })
}

/// Signals of cluster parts that run in their own threads, until the part is reflected on.
static PART_SIGNALS: std::sync::Mutex<Vec<(PathBuf, String, Signal)>> = std::sync::Mutex::new(Vec::new());

pub fn note_part_signal(ctx: &Ctx, part: &str, signal: Signal) {
    let mut list = PART_SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    if list.len() >= 1000 {
        list.remove(0);
    }
    list.push((ctx.root.clone(), part.to_string(), signal));
}

pub fn take_part_signals(ctx: &Ctx, part: &str) -> Vec<Signal> {
    let mut list = PART_SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    let mut taken = Vec::new();
    list.retain(|(root, p, s)| {
        let mine = *root == ctx.root && p == part;
        if mine {
            taken.push(s.clone());
        }
        !mine
    });
    taken
}

fn blob_reflections_path(ctx: &Ctx) -> PathBuf {
    ctx.root.join("memory").join("blob-reflections.json")
}

fn load_blob_reflections(ctx: &Ctx) -> Vec<BlobTriple> {
    fs::read_to_string(blob_reflections_path(ctx))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<BlobTriple>>(&s).ok())
        .unwrap_or_default()
}

fn save_blob_reflections(ctx: &Ctx, list: &[BlobTriple]) -> Result<(), String> {
    let path = blob_reflections_path(ctx);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("cannot create memory dir: {}", e))?;
    }
    crate::fslock::write_atomic(&path, serde_json::to_string_pretty(list).unwrap_or_default().as_bytes())
        .map_err(|e| format!("cannot save blob reflections: {}", e))
}

/// Records and deduplicates one Blob self-reflection triple `(trigger, cause, rule)`. Only a `Passed` outcome raises the
/// utility, `Failed` lowers it, `Unknown` leaves it. A node with 3 real passes and utility >= 0.80 goes from
/// `blob:<name>` to `shared`; a fail that pushes it below 0.80 takes it back.
pub fn record_blob_reflection(ctx: &Ctx, blob: &str, trigger: &str, cause: &str, rule: &str, outcome: Outcome) -> Result<BlobTriple, String> {
    let b = blob.trim().trim_start_matches('$').to_lowercase();
    let tr = trigger.trim();
    let ca = cause.trim();
    let ru = rule.trim();
    if b.is_empty() || tr.is_empty() || ru.is_empty() {
        return Err("blob, trigger and rule must be non-empty".to_string());
    }
    let _lock = crate::fslock::Lock::take(&ctx.root, "blob-reflections.lock")?;
    let mut all = load_blob_reflections(ctx);
    let own_scope = format!("blob:{}", b);
    let idx = all.iter().position(|x| {
        (x.scope == own_scope || x.scope == "shared")
            && x.trigger.eq_ignore_ascii_case(tr)
            && x.rule.eq_ignore_ascii_case(ru)
    });
    let i = match idx {
        Some(i) => i,
        None => {
            all.push(BlobTriple {
                trigger: tr.to_string(),
                cause: String::new(),
                rule: ru.to_string(),
                uses: 0,
                utility: match outcome { Outcome::Passed => 0.60, Outcome::Failed => 0.60, Outcome::Unknown => 0.50 },
                scope: own_scope,
                updated_at: 0,
                passes: 0,
                fails: 0,
                owner: b.clone(),
            });
            all.len() - 1
        }
    };
    let entry = &mut all[i];
    let fresh = idx.is_none();
    entry.uses = entry.uses.saturating_add(1);
    match outcome {
        Outcome::Passed => {
            entry.passes = entry.passes.saturating_add(1);
            if !fresh {
                entry.utility = (entry.utility * 0.85 + 0.35).min(1.0);
            }
        }
        Outcome::Failed => {
            entry.fails = entry.fails.saturating_add(1);
            entry.utility *= 0.5;
        }
        Outcome::Unknown => {}
    }
    if !ca.is_empty() {
        entry.cause = ca.to_string();
    }
    entry.updated_at = now();
    if outcome == Outcome::Passed && entry.passes >= 3 && entry.utility >= 0.80 {
        entry.scope = "shared".to_string();
    } else if outcome == Outcome::Failed && entry.scope == "shared" && entry.utility < 0.80 {
        entry.scope = format!("blob:{}", if entry.owner.is_empty() { &b } else { &entry.owner });
    }
    let updated = entry.clone();
    save_blob_reflections(ctx, &all)?;
    Ok(updated)
}

/// Shared outcome-to-triple helper for post-turn (`agentchat`) and post-part (`clusters`) reflection (§8.2). It stores
/// what was checked and how it ended. Without a signal there is nothing to learn and nothing is stored.
pub fn record_outcome_reflection(ctx: &Ctx, blob: &str, task: &str, signals: &[Signal]) {
    let trigger = short(task.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(""), 120);
    if trigger.is_empty() {
        return;
    }
    // The last result of the same check counts: a test that failed and passes after the fix passed.
    let mut last: Vec<&Signal> = Vec::new();
    for s in signals.iter().filter(|s| s.outcome != Outcome::Unknown) {
        last.retain(|x| x.what != s.what);
        last.push(s);
    }
    for s in last {
        let cause = if s.outcome == Outcome::Passed { "passed" } else { "failed" };
        let _ = record_blob_reflection(ctx, blob, &trigger, cause, &s.what, s.outcome);
    }
}

/// Below this score (time-decayed utility plus 0.25 per query word) a node is not worth prompt space.
const BLOB_MIN_SCORE: f64 = 0.75;
/// Upper bound of the whole reflection block a prompt gets, header included.
const BLOB_MAX_TOKENS: usize = 260;

/// A promoted node of an older build never saw a real signal: it stays hidden until it has one.
fn unproven_shared(t: &BlobTriple) -> bool {
    t.scope == "shared" && t.passes == 0
}

/// Returns up to `k` highest-scoring Blob reflection triples visible to `blob` (its namespace plus `shared`),
/// weighted by time-decayed utility and query token overlap. Only whole entries that fit the token cap come back.
pub fn blob_top_k(ctx: &Ctx, blob: &str, query: &str, k: usize) -> Vec<BlobTriple> {
    let b = blob.trim().trim_start_matches('$').to_lowercase();
    let own_scope = format!("blob:{}", b);
    let ts = now();
    let q_words: HashSet<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 2)
        .map(|w| w.to_lowercase())
        .collect();
    let mut scored: Vec<(f64, BlobTriple)> = load_blob_reflections(ctx)
        .into_iter()
        .filter(|t| (t.scope == own_scope || t.scope == "shared") && !unproven_shared(t))
        .map(|t| {
            let age_days = ts.saturating_sub(t.updated_at) as f64 / (DAY as f64);
            let decayed = t.utility * 0.99_f64.powf(age_days.max(0.0));
            let hay = format!("{} {} {}", t.trigger, t.cause, t.rule).to_lowercase();
            let hits = q_words.iter().filter(|w| hay.contains(w.as_str())).count() as f64;
            let score = decayed + 0.25 * hits;
            (score, t)
        })
        .filter(|(score, _)| *score >= BLOB_MIN_SCORE)
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    // The longest form a caller writes; the text is measured as one piece so rounding cannot add up.
    let mut text = "Learned reflections (Master Graph):\n".to_string();
    let mut out = Vec::new();
    for (_, t) in scored {
        if out.len() >= k.clamp(1, 20) {
            break;
        }
        let next = format!("{}- [{}] {}: {} -> {}\n", text, t.scope, t.trigger, t.cause, t.rule);
        if crate::clusters::estimate_tokens(&next) <= BLOB_MAX_TOKENS {
            text = next;
            out.push(t);
        }
    }
    out
}

fn blob_nodes(ctx: &Ctx) -> Vec<Node> {
    let rel_path = blob_reflections_path(ctx).to_string_lossy().to_string();
    load_blob_reflections(ctx)
        .into_iter()
        .enumerate()
        .map(|(i, t)| {
            let shared = t.scope == "shared" && !unproven_shared(&t);
            Node {
                id: format!("blob:{}:{}", t.scope, i + 1),
                title: t.trigger.clone(),
                kind: if shared { Kind::Rule } else { Kind::Note },
                scope: if shared { Scope::Global } else { Scope::Project },
                level: if shared { 3 } else { 2 },
                uses: t.uses as u64,
                added: t.updated_at,
                changed: t.updated_at,
                text: format!("Trigger: {}\nCause: {}\nRule: {} (utility {:.2}, scope {})", t.trigger, t.cause, t.rule, t.utility, t.scope),
                path: rel_path.clone(),
            }
        })
        .collect()
}
