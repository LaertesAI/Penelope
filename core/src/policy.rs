//! The local privacy policy: what must not reach a model beyond secrets (`privacy.rs`) and personal data (`pii.rs`).
//! The rule format is the one of the Laertes Messages API (`messages-api/src/policy.rs`), so one file works in both
//! places: `{"defaults": true, "rules": [{"id": "codenames", "type": "term", "values": ["Project Odysseus"], "action": "block"}]}`.
//!
//! Rule types: `term` (`values`, whole words, any case), `regex` (`pattern`), `cidr` (`values`, IPv4 ranges),
//! `marker` (`values`, whole words, exact case) and `path` (`globs`; always blocks). Actions:
//! * `block` refuses the turn or the tool result. The message names the rule id, never the matched text.
//! * `redact` swaps the match for a reversible placeholder `[[POLICY_RULE_xxxxxxxxxx]]`. The value stays on this
//!   machine and returns only in what the person sees (`restore`: the answer, the tool output on the screen).
//! * `replace` swaps the match for `[masked:policy:<id>]`. It cannot be undone.
//!
//! Built-in defaults, on unless the user or organization file says `"defaults": false`: private key blocks, `.env`
//! files and `.env`-style content, credential files and the marker `laertes:block`.
//!
//! Files, strongest first: the organization copy `~/.penelope/privacy-policy.org.json` (written by a sync, never by a
//! model), the user file `~/.penelope/privacy-policy.json` and the project file `.penelope/privacy-policy.json`. A
//! later file only adds rules. It cannot switch the defaults off, and a rule that reuses the id of an earlier file is
//! ignored (the earlier rule stays). A file that does not parse stops every request that would pass through it: the
//! policy never falls back to no policy.
//!
//! Where it applies: `tools::guard_count` (the prompt and everything that goes to a model through the guard),
//! `route::dispatch_as` (the paths of a tool call and every tool result, on every backend and in the MCP server of the
//! claude command), the start of a turn, and `llm::send` for the request of every HTTP model (`net`).

use crate::config::Ctx;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub const USER_FILE: &str = "privacy-policy.json";
pub const ORG_FILE: &str = "privacy-policy.org.json";
/// The file names that no tool of Penelope reads: the rules name what must stay secret, the vault holds the originals.
const SECRET_FILES: [&str; 2] = [USER_FILE, ORG_FILE];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Redact,
    Replace,
    Block,
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Action::Redact => "redact",
            Action::Replace => "replace",
            Action::Block => "block",
        }
    }
}

/// Which file a rule came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    Org,
    User,
    Project,
    Default,
}

impl Layer {
    pub fn name(self) -> &'static str {
        match self {
            Layer::Org => "organization",
            Layer::User => "user",
            Layer::Project => "project",
            Layer::Default => "built-in",
        }
    }
}

#[derive(Debug)]
enum Matcher {
    /// term, regex and marker rules compile to one regex
    Text(Regex),
    Cidr(Vec<(u32, u32)>),
    Paths { globs: Vec<Regex>, anywhere: bool, except: Option<Regex> },
    PrivateKey,
    EnvContent,
}

#[derive(Debug)]
pub struct Rule {
    pub id: String,
    pub action: Action,
    pub layer: Layer,
    kind: &'static str,
    /// How many values or globs the rule lists (1 for a regex).
    size: usize,
    m: Matcher,
}

/// What one rule changed: its id, action and the number of matches.
pub type Count = (String, Action, usize);

fn glob_re(g: &str) -> Result<Regex, String> {
    let mut out = String::from("(?:^|/)");
    let mut it = g.trim_start_matches("./").chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '*' if it.peek() == Some(&'*') => {
                it.next();
                if it.peek() == Some(&'/') {
                    it.next();
                    out.push_str("(?:.*/)?");
                } else {
                    out.push_str(".*");
                }
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            c => out.push_str(&regex::escape(&c.to_string())),
        }
    }
    out.push('$');
    RegexBuilder::new(&out).case_insensitive(true).size_limit(1 << 20).build().map_err(|e| format!("glob {g:?}: {e}"))
}

fn word_alt(values: &[String], ci: bool) -> Result<Regex, String> {
    let parts: Vec<String> = values.iter().filter(|v| !v.is_empty()).map(|v| {
        let b = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let (l, r) = (if b(v.chars().next()) { r"\b" } else { "" }, if b(v.chars().last()) { r"\b" } else { "" });
        format!("{l}{}{r}", regex::escape(v))
    }).collect();
    if parts.is_empty() {
        return Err("a rule needs at least one value".into());
    }
    RegexBuilder::new(&parts.join("|")).case_insensitive(ci).size_limit(2 << 20).build().map_err(|e| e.to_string())
}

fn cidr(s: &str) -> Result<(u32, u32), String> {
    let (ip, bits) = s.split_once('/').unwrap_or((s, "32"));
    let ip: std::net::Ipv4Addr = ip.trim().parse().map_err(|_| format!("bad IPv4 range {s:?}"))?;
    let bits: u32 = bits.trim().parse().map_err(|_| format!("bad prefix in {s:?}"))?;
    if bits > 32 {
        return Err(format!("bad prefix in {s:?}"));
    }
    let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
    Ok((u32::from(ip) & mask, mask))
}

fn strings(v: &Value, key: &str) -> Result<Vec<String>, String> {
    v.get(key).and_then(|x| x.as_array()).ok_or_else(|| format!("`{key}` must be a list"))?
        .iter().map(|x| x.as_str().map(String::from).ok_or_else(|| format!("`{key}` holds a non-string"))).collect()
}

impl Rule {
    fn parse(v: &Value, layer: Layer) -> Result<Rule, String> {
        let id = v.get("id").and_then(|i| i.as_str()).filter(|i| !i.is_empty() && i.len() <= 80 && i.chars().all(|c| c.is_ascii_graphic()))
            .ok_or("a rule needs an `id` (printable, up to 80 characters)")?.to_string();
        let err = |e: String| format!("rule {id}: {e}");
        if id.starts_with("default.") {
            return Err(err("ids that start with `default.` belong to the built-in rules".into()));
        }
        let action = match v.get("action").and_then(|a| a.as_str()) {
            Some("block") | None => Action::Block,
            Some("redact") => Action::Redact,
            Some("replace") => Action::Replace,
            Some(o) => return Err(err(format!("unknown action {o:?}"))),
        };
        let kind = v.get("type").and_then(|t| t.as_str()).ok_or_else(|| err("missing `type`".into()))?;
        let (m, action, kind, size) = match kind {
            "term" => { let vals = strings(v, "values").map_err(&err)?; (Matcher::Text(word_alt(&vals, true).map_err(&err)?), action, "term", vals.len()) }
            "marker" => { let vals = strings(v, "values").map_err(&err)?; (Matcher::Text(word_alt(&vals, false).map_err(&err)?), action, "marker", vals.len()) }
            "regex" => {
                let p = v.get("pattern").and_then(|p| p.as_str()).ok_or_else(|| err("missing `pattern`".into()))?;
                (Matcher::Text(RegexBuilder::new(p).size_limit(2 << 20).build().map_err(|e| err(e.to_string()))?), action, "regex", 1)
            }
            "cidr" => {
                let vals = strings(v, "values").map_err(&err)?;
                (Matcher::Cidr(vals.iter().map(|s| cidr(s)).collect::<Result<_, _>>().map_err(&err)?), action, "cidr", vals.len())
            }
            "path" => {
                let vals = strings(v, "globs").map_err(&err)?;
                let globs = vals.iter().map(|g| glob_re(g)).collect::<Result<Vec<_>, _>>().map_err(&err)?;
                (Matcher::Paths { globs, anywhere: v.get("scope").and_then(|s| s.as_str()) == Some("anywhere"), except: None }, Action::Block, "path", vals.len())
            }
            o => return Err(err(format!("unknown type {o:?}"))),
        };
        Ok(Rule { id, action, layer, kind, size, m })
    }
}

fn private_key_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----").unwrap())
}

fn block_marker_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"laertes:\s*block\b").unwrap())
}

fn env_line_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?m)^[ \t]*(?:export[ \t]+)?([A-Za-z][A-Za-z0-9_]{2,})[ \t]*=[ \t]*["']?([^\s"'#]{1,200})"#).unwrap())
}

/// `.env`-style content: three or more `KEY=value` lines, one of them a secret-looking key with a real value.
fn env_content(text: &str) -> bool {
    static SECRET_KEY: OnceLock<Regex> = OnceLock::new();
    let key = SECRET_KEY.get_or_init(|| Regex::new(r"(?i)password|passwd|secret|token|api_?key|private_?key|access_?key|database_url|dsn|credential").unwrap());
    let (mut lines, mut real) = (0, false);
    for c in env_line_re().captures_iter(text) {
        lines += 1;
        let (k, v) = (&c[1], c[2].to_ascii_lowercase());
        let dummy = v.len() < 6 || ["changeme", "your", "xxx", "example", "placeholder", "<", "${", "$(", "todo"].iter().any(|d| v.starts_with(d) || v.contains(d)) || v.chars().all(|ch| ch == '*');
        if key.is_match(k) && !dummy {
            real = true;
        }
    }
    lines >= 3 && real
}

fn normalize_path(p: &str) -> String {
    let p = p.trim().trim_matches(|c| matches!(c, '"' | '\'' | '`' | ',' | ';' | '(' | ')'));
    let p = p.strip_prefix("file://").unwrap_or(p).replace('\\', "/");
    let p = p.trim_start_matches("./");
    let p = if p.starts_with("a/") || p.starts_with("b/") { &p[2..] } else { p };
    p.to_string()
}

fn path_like(w: &str) -> bool {
    w.len() <= 400 && (w.contains('/') || w.starts_with('.') || w.rsplit_once('.').is_some_and(|(_, e)| !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric())))
}

/// Paths a tool output names: `path:12:` prefixes and diff headers.
pub fn output_paths(text: &str) -> Vec<String> {
    static GREP: OnceLock<Regex> = OnceLock::new();
    static DIFF: OnceLock<Regex> = OnceLock::new();
    let grep = GREP.get_or_init(|| Regex::new(r"(?m)^([^\s:]{1,300}):\d+[:-]").unwrap());
    let diff = DIFF.get_or_init(|| Regex::new(r"(?m)^(?:diff --git a/(\S+)|\+\+\+ b/(\S+)|--- a/(\S+))").unwrap());
    let mut v: Vec<String> = Vec::new();
    for c in grep.captures_iter(text) {
        v.push(c[1].to_string());
    }
    for c in diff.captures_iter(text) {
        v.extend((1..=3).filter_map(|i| c.get(i)).map(|m| m.as_str().to_string()));
    }
    v.sort();
    v.dedup();
    v
}

/// Path candidates of a tool call: values under path-like keys, and the words of a shell command.
pub fn call_paths(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                let k = k.to_ascii_lowercase();
                match (k.as_str(), x) {
                    ("path" | "file_path" | "filepath" | "file" | "filename" | "notebook_path" | "target_file" | "target" | "source" | "dest" | "destination" | "cwd" | "dir" | "directory", Value::String(s)) => out.push(s.clone()),
                    ("paths" | "files", Value::Array(a)) => out.extend(a.iter().filter_map(|s| s.as_str().map(String::from))),
                    ("command" | "cmd" | "script", Value::String(s)) => out.extend(s.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '&' | '|' | '<' | '>' | '(' | ')' | '=')).filter(|w| path_like(w)).map(String::from)),
                    _ => call_paths(x, out),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| call_paths(x, out)),
        _ => {}
    }
}

fn path_match(globs: &[Regex], except: &Option<Regex>, p: &str) -> bool {
    !p.is_empty() && globs.iter().any(|g| g.is_match(p)) && !except.as_ref().is_some_and(|e| e.is_match(p))
}

fn ip_spans(text: &str) -> impl Iterator<Item = (usize, usize, u32)> + '_ {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").unwrap()).find_iter(text).filter_map(|m| m.as_str().parse::<std::net::Ipv4Addr>().ok().map(|ip| (m.start(), m.end(), u32::from(ip))))
}

/// A rule that fired.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub rule: String,
    pub layer: Layer,
}

#[derive(Debug, Default)]
pub struct Policy {
    rules: Vec<Rule>,
    /// What the loader ignored or overruled, for `penelope privacy policy show`.
    pub problems: Vec<String>,
    /// The policy files that were read: layer and path.
    pub files: Vec<(Layer, PathBuf)>,
}

struct Raw {
    rules: Vec<Rule>,
    defaults: Option<bool>,
}

fn parse_raw(v: &Value, layer: Layer) -> Result<Raw, String> {
    if !v.is_object() {
        return Err("the policy must be a JSON object".to_string());
    }
    let rules = match v.get("rules") {
        None => Vec::new(),
        Some(r) => r.as_array().ok_or("`rules` must be a list")?.iter().map(|r| Rule::parse(r, layer)).collect::<Result<Vec<_>, _>>()?,
    };
    let mut seen = HashSet::new();
    for r in &rules {
        if !seen.insert(r.id.clone()) {
            return Err(format!("rule id {:?} is used twice", r.id));
        }
    }
    Ok(Raw { rules, defaults: v.get("defaults").and_then(|d| d.as_bool()) })
}

fn defaults() -> Vec<Rule> {
    let g = |globs: &[&str], except: Option<&str>| Matcher::Paths {
        globs: globs.iter().map(|g| glob_re(g).unwrap()).collect(),
        anywhere: false,
        except: except.map(|e| RegexBuilder::new(e).case_insensitive(true).build().unwrap()),
    };
    let rule = |id: &str, kind: &'static str, size: usize, m: Matcher| Rule { id: id.into(), action: Action::Block, layer: Layer::Default, kind, size, m };
    vec![
        rule("default.private-key", "content", 1, Matcher::PrivateKey),
        rule("default.env-file", "path", 3, g(&[".env", ".env.*", "*.env"], Some(r"\.(example|sample|template|dist|defaults|schema)$"))),
        rule("default.env-content", "content", 1, Matcher::EnvContent),
        rule("default.credential-file", "path", 24, g(&[".ssh/**", "id_rsa", "id_dsa", "id_ecdsa", "id_ed25519", "*.p12", "*.pfx", "*.jks", "*.keystore", ".npmrc", ".pypirc", ".netrc", ".git-credentials",
                                                         ".aws/credentials", ".docker/config.json", ".kube/config", "kubeconfig", "service-account*.json", "credentials.json", "secrets.yml", "secrets.yaml",
                                                         "*.tfstate", ".htpasswd", "*.kdbx", ".vault-pass*"], Some(r"\.pub$"))),
        rule("default.block-marker", "marker", 1, Matcher::Text(block_marker_re().clone())),
    ]
}

impl Policy {
    /// The built-in rules alone.
    pub fn defaults_only() -> Policy {
        Policy { rules: defaults(), ..Policy::default() }
    }

    /// No rules at all, not even the built-in ones.
    pub fn empty() -> Policy {
        Policy::default()
    }

    /// One policy from the three parts. Earlier parts win: a later rule that reuses an id is dropped, and a later part
    /// cannot switch the built-in rules off.
    fn assemble(parts: Vec<(Layer, Option<Raw>)>) -> Policy {
        let mut problems = Vec::new();
        let org_present = parts.iter().any(|(l, r)| *l == Layer::Org && r.is_some());
        let mut defaults_on = true;
        for (layer, raw) in &parts {
            let Some(raw) = raw else { continue };
            if raw.defaults == Some(false) {
                match layer {
                    Layer::Org => defaults_on = false,
                    Layer::User if !org_present => defaults_on = false,
                    _ => problems.push(format!("{} file: \"defaults\": false is ignored, the built-in rules stay on (a later file only adds rules)", layer.name())),
                }
            }
        }
        let mut rules: Vec<Rule> = Vec::new();
        for (layer, raw) in parts {
            let Some(raw) = raw else { continue };
            for r in raw.rules {
                match rules.iter().find(|x| x.id == r.id) {
                    Some(first) => problems.push(format!("{} rule {} is ignored: the {} policy already has a rule with this id", layer.name(), r.id, first.layer.name())),
                    None => rules.push(r),
                }
            }
        }
        if defaults_on {
            rules.extend(defaults());
        }
        Policy { rules, problems, files: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// One line per rule for `show`: id, layer, type, action, how many values or globs.
    pub fn summary(&self) -> Vec<(String, Layer, &'static str, Action, usize)> {
        self.rules.iter().map(|r| (r.id.clone(), r.layer, r.kind, r.action, r.size)).collect()
    }

    /// First blocking rule that matches the text.
    pub fn block_text(&self, text: &str) -> Option<Hit> {
        for r in &self.rules {
            if r.action != Action::Block {
                continue;
            }
            let hit = match &r.m {
                Matcher::Text(re) => re.is_match(text),
                Matcher::Cidr(nets) => ip_spans(text).any(|(_, _, ip)| nets.iter().any(|(n, m)| ip & m == *n)),
                Matcher::PrivateKey => private_key_re().is_match(text),
                Matcher::EnvContent => env_content(text),
                Matcher::Paths { globs, anywhere: true, except } => text.split_whitespace().map(normalize_path).any(|w| path_like(&w) && path_match(globs, except, &w)),
                Matcher::Paths { .. } => false,
            };
            if hit {
                return Some(Hit { rule: r.id.clone(), layer: r.layer });
            }
        }
        None
    }

    /// First path rule that matches one of the paths.
    pub fn block_paths<S: AsRef<str>>(&self, paths: &[S]) -> Option<Hit> {
        for r in &self.rules {
            if let Matcher::Paths { globs, except, .. } = &r.m {
                if paths.iter().any(|p| path_match(globs, except, &normalize_path(p.as_ref()))) {
                    return Some(Hit { rule: r.id.clone(), layer: r.layer });
                }
            }
        }
        None
    }

    /// Applies the `redact` and `replace` rules. `placeholder(value)` makes the reversible placeholder of a `redact`
    /// match. Returns the new text; `counts` gets, per rule, how many matches changed.
    pub fn rewrite(&self, text: &str, placeholder: &mut dyn FnMut(&str) -> String, counts: &mut Vec<Count>) -> String {
        let mut spans: Vec<(usize, usize, usize)> = Vec::new(); // start, end, rule index
        for (i, r) in self.rules.iter().enumerate() {
            if r.action == Action::Block {
                continue;
            }
            match &r.m {
                Matcher::Text(re) => spans.extend(re.find_iter(text).map(|m| (m.start(), m.end(), i))),
                Matcher::Cidr(nets) => spans.extend(ip_spans(text).filter(|(_, _, ip)| nets.iter().any(|(n, m)| ip & m == *n)).map(|(s, e, _)| (s, e, i))),
                _ => {}
            }
        }
        if spans.is_empty() {
            return text.to_string();
        }
        spans.sort();
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for (s, e, i) in spans {
            if s < last {
                continue;
            }
            let r = &self.rules[i];
            out.push_str(&text[last..s]);
            match r.action {
                Action::Redact => out.push_str(&placeholder(&text[s..e])),
                _ => {
                    out.push_str("[masked:policy:");
                    out.push_str(&r.id);
                    out.push(']');
                }
            }
            match counts.iter_mut().find(|c| c.0 == r.id) {
                Some(c) => c.2 += 1,
                None => counts.push((r.id.clone(), r.action, 1)),
            }
            last = e;
        }
        out.push_str(&text[last..]);
        out
    }

    pub fn rewrites(&self) -> bool {
        self.rules.iter().any(|r| r.action != Action::Block)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------------------------------------------

/// The folder of the user and organization files. `~/.penelope`, unless a test names another one.
fn home(ctx: &Ctx) -> PathBuf {
    ctx.cfg["_policy_home"].as_str().filter(|h| !h.is_empty()).map(PathBuf::from).unwrap_or_else(crate::platform::penelope_home)
}

/// The three files of a context: organization, user, project. The project file is left out when it is the user file
/// (a project folder that is the home folder).
pub fn paths(ctx: &Ctx) -> Vec<(Layer, PathBuf)> {
    let home = home(ctx);
    let (org, user, project) = (home.join(ORG_FILE), home.join(USER_FILE), ctx.root.join(USER_FILE));
    let same = |a: &Path, b: &Path| a == b || (a.exists() && b.exists() && std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok());
    let mut out = vec![(Layer::Org, org), (Layer::User, user.clone())];
    if !same(&project, &user) {
        out.push((Layer::Project, project));
    }
    out
}

fn read_layer(layer: Layer, path: &Path) -> Result<Option<Raw>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: cannot read: {}", path.display(), e)),
    };
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{}: not valid JSON: {}", path.display(), e))?;
    parse_raw(&v, layer).map(Some).map_err(|e| format!("{}: {}", path.display(), e))
}

/// Reads the files and builds the policy. Err names the file that did not load.
pub fn load_fresh(ctx: &Ctx) -> Result<Policy, String> {
    let mut parts = Vec::new();
    let mut files = Vec::new();
    for (layer, path) in paths(ctx) {
        let raw = read_layer(layer, &path)?;
        if raw.is_some() {
            files.push((layer, path));
        }
        parts.push((layer, raw));
    }
    let mut policy = Policy::assemble(parts);
    policy.files = files;
    Ok(policy)
}

type Cached = (String, Result<Arc<Policy>, String>);

fn signature(ctx: &Ctx) -> String {
    paths(ctx).iter().map(|(_, p)| match std::fs::metadata(p) {
        Ok(m) => format!("{}:{}:{:?}", p.display(), m.len(), m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos())),
        Err(_) => format!("{}:none", p.display()),
    }).collect::<Vec<_>>().join("|")
}

/// The policy of a context, read again when a file changed. Err when a file is broken: the caller refuses.
pub fn load(ctx: &Ctx) -> Result<Arc<Policy>, String> {
    static CACHE: Mutex<Vec<Cached>> = Mutex::new(Vec::new());
    let sig = signature(ctx);
    if let Some((_, r)) = CACHE.lock().ok().and_then(|c| c.iter().find(|(s, _)| *s == sig).cloned()) {
        return r;
    }
    let made = load_fresh(ctx).map(Arc::new);
    if let Ok(mut c) = CACHE.lock() {
        if c.len() >= 32 {
            c.clear();
        }
        c.push((sig, made.clone()));
    }
    made
}

fn broken(why: &str) -> String {
    format!("NOT sent. The privacy policy cannot be read, so nothing goes to a model until it is fixed. {} (penelope privacy policy check FILE)", why)
}

/// The refusal text of a blocking rule. It names the rule and never the text it matched.
pub fn refusal(rule: &str) -> String {
    format!("NOT sent. Privacy policy rule {} blocks this. The text did not go to a model. (penelope privacy policy show)", rule)
}

/// Err(refusal) when a blocking rule matches the text, or when the policy cannot be read.
pub fn check(ctx: &Ctx, text: &str) -> Result<(), String> {
    let policy = load(ctx).map_err(|e| broken(&e))?;
    match policy.block_text(text) {
        Some(hit) => Err(refusal(&hit.rule)),
        None => Ok(()),
    }
}

/// The `redact` and `replace` rules over a text, and the number of matches.
pub fn rewrite(ctx: &Ctx, text: &str) -> Result<(String, usize), String> {
    let policy = load(ctx).map_err(|e| broken(&e))?;
    Ok(rewrite_with(&policy, text))
}

fn rewrite_with(policy: &Policy, text: &str) -> (String, usize) {
    if !policy.rewrites() {
        return (text.to_string(), 0);
    }
    let mut counts = Vec::new();
    let out = policy.rewrite(text, &mut |v| remember(v), &mut counts);
    (out, counts.iter().map(|c| c.2).sum())
}

/// A text on its way to a model: refused when a rule blocks it, else rewritten.
pub fn outbound(ctx: &Ctx, text: &str) -> Result<String, String> {
    check(ctx, text)?;
    rewrite(ctx, text).map(|(t, _)| t)
}

/// The refusal for a turn whose prompt a rule blocks, else None.
pub fn refuse_turn(ctx: &Ctx, prompt: &str) -> Option<String> {
    check(ctx, prompt).err()
}

/// The paths of a tool call against the path rules, before the tool runs. The policy files and the placeholder table
/// are never readable by a tool, whatever the rules say.
pub fn check_call(ctx: &Ctx, name: &str, args: &Value) -> Result<(), String> {
    let mut paths = Vec::new();
    call_paths(args, &mut paths);
    if paths.is_empty() {
        return Ok(());
    }
    if paths.iter().any(|p| {
        let base = normalize_path(p).rsplit('/').next().unwrap_or("").to_string();
        SECRET_FILES.contains(&base.as_str()) || base.starts_with("penelope-policy-vault-")
    }) {
        return Err(format!("NOT called. {} would read a privacy policy file or the placeholder table. No tool opens them.", name));
    }
    let policy = load(ctx).map_err(|e| broken(&e))?;
    match policy.block_paths(&paths) {
        Some(hit) => Err(format!("NOT called. Privacy policy rule {} blocks the path this call names. The file was not read. (penelope privacy policy show)", hit.rule)),
        None => Ok(()),
    }
}

/// A tool result on its way to a model: the paths it names against the path rules, the text against the blocking
/// rules, then the rewriting rules.
pub fn check_result(ctx: &Ctx, name: &str, text: &str) -> Result<String, String> {
    let policy = load(ctx).map_err(|e| broken(&e))?;
    let refuse = |rule: &str| format!("NOT returned. Privacy policy rule {} blocks the result of {}. It did not go to a model. (penelope privacy policy show)", rule, name);
    if let Some(hit) = policy.block_text(text) {
        return Err(refuse(&hit.rule));
    }
    if let Some(hit) = policy.block_paths(&output_paths(text)) {
        return Err(refuse(&hit.rule));
    }
    Ok(rewrite_with(&policy, text).0)
}

// ---------------------------------------------------------------------------------------------------------------
// The placeholder table
// ---------------------------------------------------------------------------------------------------------------

const PREFIX: &str = "[[POLICY_RULE_";

static VAULT: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// True once a child process that redacts or restores shares the table (`vault_env`), or in that child itself.
static SHARED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn shared() -> bool {
    SHARED.load(std::sync::atomic::Ordering::SeqCst) || std::env::var_os("PENELOPE_POLICY_VAULT").is_some()
}

/// The value of `PENELOPE_POLICY_VAULT` for the environment of an MCP server that this process starts. From then on
/// the table also lives in the file, so the answer that this process shows can be restored.
pub fn vault_env() -> String {
    SHARED.store(true, std::sync::atomic::Ordering::SeqCst);
    vault_path()
}

/// The file that carries the table to the process that shows the answer. The MCP server of the claude command is a
/// child process: it redacts, the parent restores. The path holds a random part that the model never sees.
pub fn vault_path() -> String {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        std::env::var("PENELOPE_POLICY_VAULT").ok().filter(|p| !p.is_empty())
            .unwrap_or_else(|| std::env::temp_dir().join(format!("penelope-policy-vault-{}.json", crate::claudecli::nonce())).to_string_lossy().to_string())
    }).clone()
}

/// The placeholder of a value: the same value gives the same text for the whole run, so a cached prompt stays valid.
pub fn placeholder_of(value: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (vault_path(), value).hash(&mut h);
    format!("{}{:010x}]]", PREFIX, h.finish() & 0xff_ffff_ffff)
}

fn read_vault_file() -> Vec<(String, String)> {
    std::fs::read_to_string(vault_path()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect())).unwrap_or_default()
}

fn write_vault_file(entries: &[(String, String)]) {
    let path = vault_path();
    let map: serde_json::Map<String, Value> = entries.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(mut f) = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path) {
            let _ = f.write_all(Value::Object(map).to_string().as_bytes());
        }
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::write(&path, Value::Object(map).to_string());
    }
}

/// Stores a value under its placeholder (in memory and in the table file) and returns the placeholder.
fn remember(value: &str) -> String {
    let ph = placeholder_of(value);
    if let Ok(mut v) = VAULT.lock() {
        if !v.iter().any(|(k, _)| *k == ph) {
            v.push((ph.clone(), value.to_string()));
        }
        if shared() {
            let mut all = read_vault_file();
            if !all.iter().any(|(k, _)| *k == ph) {
                all.push((ph.clone(), value.to_string()));
                write_vault_file(&all);
            }
        }
    }
    ph
}

/// True while this run holds placeholders (here or in the table of a child process).
pub fn has_placeholders() -> bool {
    VAULT.lock().map(|v| !v.is_empty()).unwrap_or(false) || (shared() && std::path::Path::new(&vault_path()).exists())
}

/// Puts the original values back. Only for what the person reads: never for a request to a model.
pub fn restore(text: &str) -> String {
    if !text.contains(PREFIX) {
        return text.to_string();
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\[\[POLICY_RULE_[0-9a-f]{10}\]\]").unwrap());
    let mut table = VAULT.lock().map(|v| v.clone()).unwrap_or_default();
    let mut loaded = false;
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for m in re.find_iter(text) {
        out.push_str(&text[last..m.start()]);
        let mut found = table.iter().find(|(k, _)| k == m.as_str()).map(|(_, v)| v.clone());
        if found.is_none() && !loaded && shared() {
            loaded = true;
            table.extend(read_vault_file());
            found = table.iter().find(|(k, _)| k == m.as_str()).map(|(_, v)| v.clone());
        }
        out.push_str(found.as_deref().unwrap_or(m.as_str()));
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

// ---------------------------------------------------------------------------------------------------------------
// The net under every HTTP request
// ---------------------------------------------------------------------------------------------------------------

static PROCESS: Mutex<Option<Result<Arc<Policy>, String>>> = Mutex::new(None);

#[cfg(test)]
thread_local! {
    static TEST_NET: std::cell::RefCell<Option<Arc<Policy>>> = const { std::cell::RefCell::new(None) };
}

/// Remembers the policy of a loaded config for the code that holds no config: the request layer of the HTTP models.
/// `config::load` calls it. A test run keeps its own thread-local policy instead (`set_test_net`).
pub fn configure(ctx: &Ctx) {
    if cfg!(test) {
        return;
    }
    if let Ok(mut p) = PROCESS.lock() {
        *p = Some(load(ctx));
    }
}

#[cfg(test)]
pub fn set_test_net(policy: Option<Policy>) {
    TEST_NET.with(|t| *t.borrow_mut() = policy.map(Arc::new));
}

fn net_policy() -> Option<Result<Arc<Policy>, String>> {
    #[cfg(test)]
    {
        TEST_NET.with(|t| t.borrow().clone()).map(Ok::<_, String>)
    }
    #[cfg(not(test))]
    {
        PROCESS.lock().ok().and_then(|p| p.clone())
    }
}

/// Keys whose strings are structure, not text: they never carry the policy's subject.
const STRUCTURE_KEYS: [&str; 12] = ["type", "role", "id", "name", "tool_call_id", "tool_use_id", "model", "media_type", "data", "url", "signature", "finish_reason"];

fn walk(v: &mut Value, policy: &Policy, hit: &mut Option<Hit>) {
    match v {
        Value::String(s) => {
            if hit.is_none() {
                *hit = policy.block_text(s);
            }
            if hit.is_none() && policy.rewrites() {
                *s = rewrite_with(policy, s).0;
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| walk(x, policy, hit)),
        Value::Object(o) => {
            for (k, x) in o.iter_mut() {
                if !STRUCTURE_KEYS.contains(&k.as_str()) {
                    walk(x, policy, hit);
                }
            }
        }
        _ => {}
    }
}

/// The last check before a request leaves for an HTTP model: the messages, the system prompt and the input of the
/// body go through the policy, whatever put them there (an older transcript, a skill, a path of Penelope that does
/// not use the guard). Err when a rule blocks or the policy cannot be read.
pub fn net(body: &mut Value) -> Result<(), String> {
    let Some(policy) = net_policy() else { return Ok(()) };
    let policy = policy.map_err(|e| broken(&e))?;
    let mut hit = None;
    for key in ["messages", "system", "input", "prompt", "contents", "instructions"] {
        if let Some(part) = body.get_mut(key) {
            walk(part, &policy, &mut hit);
        }
    }
    match hit {
        Some(h) => Err(refusal(&h.rule)),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// penelope privacy policy show | check FILE | test TEXT
// ---------------------------------------------------------------------------------------------------------------

pub const USAGE: &str = "usage: penelope privacy policy show | check FILE | test TEXT";

pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    match args.first().map(String::as_str).unwrap_or("") {
        "show" => show(ctx),
        "check" => {
            let file = args.get(1).ok_or(USAGE)?;
            check_file(file)
        }
        "test" => {
            let text = args[1..].join(" ");
            if text.trim().is_empty() {
                return Err(USAGE.to_string());
            }
            test_text(ctx, &text)
        }
        _ => Err(USAGE.to_string()),
    }
}

fn show(ctx: &Ctx) -> Result<String, String> {
    let policy = load_fresh(ctx)?;
    let mut out = String::from("privacy policy: on\nfiles\n");
    for (layer, path) in paths(ctx) {
        let state = if policy.files.iter().any(|(l, _)| *l == layer) { "read" } else { "not there" };
        out.push_str(&format!("  {:<13} {:<10} {}\n", layer.name(), state, path.display()));
    }
    let (user_rules, builtin) = (policy.rules.iter().filter(|r| r.layer != Layer::Default).count(), policy.rules.iter().filter(|r| r.layer == Layer::Default).count());
    out.push_str(&format!("built-in rules: {}\nrules: {} from files, {} built-in\n", if builtin > 0 { "on" } else { "off" }, user_rules, builtin));
    for (id, layer, kind, action, size) in policy.summary() {
        out.push_str(&format!("  {:<28} {:<13} {:<7} {:<8} {} value{}\n", id, layer.name(), kind, action.name(), size, if size == 1 { "" } else { "s" }));
    }
    for p in &policy.problems {
        out.push_str(&format!("ignored: {}\n", p));
    }
    out.push_str("The values of a rule are not printed.\n");
    Ok(out)
}

fn check_file(file: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read {}: {}", file, e))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{}: not valid JSON: {}", file, e))?;
    let raw = parse_raw(&v, Layer::User).map_err(|e| format!("{}: {}", file, e))?;
    let mut out = format!("{}: ok, {} rule{}", file, raw.rules.len(), if raw.rules.len() == 1 { "" } else { "s" });
    if raw.defaults == Some(false) {
        out.push_str(", built-in rules off (a project file cannot switch them off)");
    }
    out.push('\n');
    for r in &raw.rules {
        out.push_str(&format!("  {:<28} {:<7} {}\n", r.id, r.kind, r.action.name()));
    }
    let weak: Vec<&Rule> = raw.rules.iter().filter(|r| r.action != Action::Block && r.kind == "path").collect();
    if !weak.is_empty() {
        out.push_str("note: path rules always block, whatever `action` says\n");
    }
    Ok(out)
}

fn test_text(ctx: &Ctx, text: &str) -> Result<String, String> {
    let policy = load_fresh(ctx)?;
    if let Some(hit) = policy.block_text(text) {
        return Ok(format!("BLOCK rule {} ({}). The text would not go to a model.\n", hit.rule, hit.layer.name()));
    }
    let words: Vec<String> = text.split_whitespace().map(String::from).collect();
    if let Some(hit) = policy.block_paths(&words) {
        return Ok(format!("BLOCK rule {} ({}). A tool call that names this path would be refused.\n", hit.rule, hit.layer.name()));
    }
    let mut counts = Vec::new();
    let out = policy.rewrite(text, &mut |v| placeholder_of(v), &mut counts);
    if counts.is_empty() {
        return Ok("pass. No rule matches.\n".to_string());
    }
    let mut report = format!("pass, rewritten:\n{}\n", out);
    for (id, action, n) in counts {
        report.push_str(&format!("  {} {} x{}\n", action.name(), id, n));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("penelope-policy-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("home")).unwrap();
        d
    }

    /// A context whose user policy lives in `<dir>/home` and whose project is `<dir>/.penelope`.
    fn ctx_in(d: &Path) -> Ctx {
        let mut ctx = crate::config::load(&d.join(".penelope"));
        ctx.cfg["_policy_home"] = json!(d.join("home").to_string_lossy());
        ctx
    }

    fn user(d: &Path, v: Value) {
        fs::write(d.join("home").join(USER_FILE), v.to_string()).unwrap();
    }

    fn pol(v: Value) -> Policy {
        let raw = parse_raw(&v, Layer::User).unwrap();
        Policy::assemble(vec![(Layer::User, Some(raw))])
    }

    #[test]
    fn term_rules_match_whole_words_in_any_case_and_block() {
        let p = pol(json!({"defaults": false, "rules": [{"id": "codenames", "type": "term", "values": ["Project Odysseus", "Kundenname AG"], "action": "block"}]}));
        assert_eq!(p.block_text("status of project   odysseus?"), None, "two spaces: not the same term");
        assert_eq!(p.block_text("status of PROJECT ODYSSEUS?").unwrap().rule, "codenames");
        assert_eq!(p.block_text("Kundenname AGB"), None);
    }

    #[test]
    fn marker_rules_are_case_sensitive_whole_words() {
        let p = pol(json!({"defaults": false, "rules": [{"id": "markers", "type": "marker", "values": ["CONFIDENTIAL", "INTERN", "VERTRAULICH", "DO-NOT-SEND"], "action": "block"}]}));
        for hit in ["// CONFIDENTIAL do not share", "# INTERN", "VERTRAULICH:", "x DO-NOT-SEND y"] {
            assert!(p.block_text(hit).is_some(), "{hit}");
        }
        for ok in ["the intern started today", "confidential is a word", "INTERNAL docs", "INTERNET"] {
            assert!(p.block_text(ok).is_none(), "{ok}");
        }
    }

    #[test]
    fn regex_and_cidr_rules_block_and_replace() {
        let p = pol(json!({"defaults": false, "rules": [
            {"id": "net", "type": "cidr", "values": ["10.0.0.0/8", "192.168.5.0/24"], "action": "block"},
            {"id": "hosts", "type": "regex", "pattern": "[a-z0-9-]+\\.corp\\.example\\.com", "action": "replace"},
            {"id": "nets2", "type": "cidr", "values": ["172.16.0.0/12"], "action": "replace"}]}));
        assert!(p.block_text("connect to 10.20.30.40 now").is_some());
        assert!(p.block_text("host 192.168.5.77").is_some());
        assert!(p.block_text("host 192.168.6.77 and 8.8.8.8 and 999.1.1.1").is_none());
        let mut c = Vec::new();
        let out = p.rewrite("ssh db1.corp.example.com via 172.16.4.2 and web.corp.example.com", &mut |_| unreachable!("replace is irreversible"), &mut c);
        assert_eq!(out, "ssh [masked:policy:hosts] via [masked:policy:nets2] and [masked:policy:hosts]");
        assert_eq!(c, vec![("hosts".to_string(), Action::Replace, 2), ("nets2".to_string(), Action::Replace, 1)]);
        assert!(!out.contains("db1") && restore(&out) == out, "nothing comes back from a replace");
    }

    #[test]
    fn redact_rules_use_reversible_placeholders_that_come_back_only_through_restore() {
        let p = pol(json!({"defaults": false, "rules": [{"id": "cust", "type": "term", "values": ["Acme Holding"], "action": "redact"}]}));
        let (out, n) = rewrite_with(&p, "Offer for Acme Holding GmbH, again Acme Holding.");
        assert_eq!(n, 2);
        assert!(!out.contains("Acme") && out.matches("[[POLICY_RULE_").count() == 2, "{}", out);
        let (first, second) = (out.find("[[").unwrap(), out.rfind("[[").unwrap());
        assert_eq!(out[first..first + 26], out[second..second + 26], "the same value has the same placeholder");
        assert_eq!(restore(&out), "Offer for Acme Holding GmbH, again Acme Holding.");
        assert!(p.block_text("Acme Holding").is_none(), "a redact rule never blocks");
        assert_eq!(restore("[[POLICY_RULE_0000000000]] stays"), "[[POLICY_RULE_0000000000]] stays", "an unknown placeholder is left alone");
    }

    #[test]
    fn path_rules_use_globs_and_always_block() {
        let p = pol(json!({"defaults": false, "rules": [{"id": "paths", "type": "path", "globs": ["internal/**", "*.secret.*", "src/**/vault.rs"], "action": "redact"}]}));
        for hit in ["internal/plan.md", "./internal/a/b.txt", "repo/internal/x", "config.secret.yaml", "a/b/prod.SECRET.json", "src/x/y/vault.rs", "src/vault.rs"] {
            assert!(p.block_paths(&[hit]).is_some(), "{hit}");
        }
        for ok in ["internals/x", "src/main.rs", "secret.txt", "docs/internal.md"] {
            assert!(p.block_paths(&[ok]).is_none(), "{ok}");
        }
        assert_eq!(p.summary()[0].3, Action::Block, "a path rule blocks whatever its action says");
    }

    #[test]
    fn the_built_in_defaults_block_keys_env_files_credentials_and_the_marker() {
        let d = Policy::defaults_only();
        assert_eq!(d.block_text("x\n-----BEGIN OPENSSH PRIVATE KEY-----\nAAA\n").unwrap().rule, "default.private-key");
        assert_eq!(d.block_text("a = 1 // laertes:block\n").unwrap().rule, "default.block-marker");
        assert_eq!(d.block_text("DB_HOST=db.internal\nDB_PASSWORD=hunter2hunter\nPORT=8080\n").unwrap().rule, "default.env-content");
        assert!(d.block_text("DB_HOST=localhost\nDB_PASSWORD=changeme\nAPI_KEY=your-key-here\n").is_none(), "dummy values pass");
        for f in [".env", "app/.env", ".env.production", "prod.env", "/home/u/.ssh/config", "id_rsa", "x/.aws/credentials", ".npmrc", "keys/server.p12", "terraform.tfstate"] {
            assert!(d.block_paths(&[f]).is_some(), "{f}");
        }
        for f in [".env.example", ".env.sample", "id_rsa.pub", "src/environment.rs", "README.md", ".envrc"] {
            assert!(d.block_paths(&[f]).is_none(), "{f}");
        }
    }

    #[test]
    fn the_defaults_are_on_without_any_file_and_a_user_file_can_turn_them_off() {
        let d = dir("defaults");
        let ctx = ctx_in(&d);
        assert!(check(&ctx, "-----BEGIN RSA PRIVATE KEY-----\nabc\n").unwrap_err().contains("default.private-key"));
        user(&d, json!({"defaults": false, "rules": []}));
        assert!(check(&ctx, "-----BEGIN RSA PRIVATE KEY-----\nabc\n").is_ok(), "the user switched the built-in rules off");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_block_message_names_the_rule_and_never_the_matched_text() {
        let d = dir("message");
        let ctx = ctx_in(&d);
        user(&d, json!({"rules": [{"id": "codenames", "type": "term", "values": ["Project Odysseus"], "action": "block"}]}));
        let said = check(&ctx, "How is project odysseus going?").unwrap_err();
        assert!(said.contains("codenames") && !said.to_lowercase().contains("odysseus"), "{}", said);
        let result = check_result(&ctx, "read", "notes about Project Odysseus").unwrap_err();
        assert!(result.contains("codenames") && result.contains("read") && !result.to_lowercase().contains("odysseus"), "{}", result);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_project_file_can_only_add_stricter_rules_and_never_relax_the_user_policy() {
        let d = dir("project");
        let ctx = ctx_in(&d);
        user(&d, json!({"rules": [{"id": "codenames", "type": "term", "values": ["Project Odysseus"], "action": "block"}]}));
        // the project file tries three ways to relax: defaults off, the same id with a weaker action, and an own rule
        fs::create_dir_all(&ctx.root).unwrap();
        fs::write(ctx.root.join(USER_FILE), json!({"defaults": false, "rules": [
            {"id": "codenames", "type": "term", "values": ["nothing at all"], "action": "replace"},
            {"id": "extra", "type": "term", "values": ["Blue Falcon"], "action": "block"}]}).to_string()).unwrap();
        assert!(check(&ctx, "Project Odysseus is late").unwrap_err().contains("codenames"), "the user rule still blocks");
        assert!(check(&ctx, "-----BEGIN RSA PRIVATE KEY-----\nabc\n").unwrap_err().contains("default.private-key"), "the project could not switch the defaults off");
        assert!(check(&ctx, "Blue Falcon next week").unwrap_err().contains("extra"), "a stricter rule of the project applies");
        let policy = load(&ctx).unwrap();
        assert!(policy.problems.iter().any(|p| p.contains("defaults") && p.contains("project")), "{:?}", policy.problems);
        assert!(policy.problems.iter().any(|p| p.contains("codenames") && p.contains("ignored")), "{:?}", policy.problems);
        let shown = show(&ctx).unwrap();
        assert!(shown.contains("ignored:") && shown.contains("extra") && !shown.contains("Odysseus") && !shown.contains("Blue Falcon"), "{}", shown);
        // the organization copy beats the user file: the user cannot switch the defaults off against it
        fs::write(d.join("home").join(ORG_FILE), json!({"rules": [{"id": "org-net", "type": "cidr", "values": ["10.0.0.0/8"], "action": "block"}]}).to_string()).unwrap();
        user(&d, json!({"defaults": false, "rules": [{"id": "org-net", "type": "term", "values": ["x"], "action": "replace"}]}));
        fs::remove_file(ctx.root.join(USER_FILE)).unwrap();
        assert!(check(&ctx, "ping 10.1.2.3").unwrap_err().contains("org-net"));
        assert!(check(&ctx, "-----BEGIN RSA PRIVATE KEY-----\nabc\n").is_err(), "the organization keeps the defaults on");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_policy_file_that_does_not_load_stops_the_text_instead_of_letting_it_pass() {
        let d = dir("broken");
        let ctx = ctx_in(&d);
        fs::write(d.join("home").join(USER_FILE), "{not json").unwrap();
        for said in [check(&ctx, "hello").unwrap_err(), check_result(&ctx, "read", "hello").unwrap_err(), check_call(&ctx, "read", &json!({"path": "a.txt"})).unwrap_err()] {
            assert!(said.contains("cannot be read") && said.contains(USER_FILE), "{}", said);
        }
        user(&d, json!({"rules": [{"id": "a", "type": "term", "values": ["x"]}, {"id": "a", "type": "term", "values": ["y"]}]}));
        assert!(check(&ctx, "hello").unwrap_err().contains("used twice"));
        user(&d, json!({"rules": [{"id": "default.mine", "type": "term", "values": ["x"]}]}));
        assert!(check(&ctx, "hello").unwrap_err().contains("built-in"));
        user(&d, json!({"rules": []}));
        assert!(check(&ctx, "hello").is_ok(), "a fixed file works at once (the cache follows the file)");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn tool_calls_and_results_go_through_the_path_and_text_rules() {
        let d = dir("calls");
        let ctx = ctx_in(&d);
        user(&d, json!({"rules": [{"id": "paths", "type": "path", "globs": ["internal/**"]}, {"id": "cust", "type": "term", "values": ["Acme Holding"], "action": "redact"}]}));
        assert!(check_call(&ctx, "read", &json!({"path": "internal/plan.md"})).unwrap_err().contains("paths"));
        assert!(check_call(&ctx, "run", &json!({"command": "cat .env | head"})).unwrap_err().contains("default.env-file"));
        assert!(check_call(&ctx, "read", &json!({"path": "src/main.rs"})).is_ok());
        assert!(check_call(&ctx, "read", &json!({"path": "/home/u/.penelope/privacy-policy.json"})).unwrap_err().contains("policy file"));
        assert!(check_call(&ctx, "grep", &json!({"path": "/tmp/penelope-policy-vault-ab12.json"})).unwrap_err().contains("placeholder table"));
        assert!(check_result(&ctx, "grep", "internal/plan.md:4: budget").unwrap_err().contains("paths"));
        assert!(check_result(&ctx, "git_diff", "diff --git a/web/.env b/web/.env\n+X=1").unwrap_err().contains("default.env-file"));
        let out = check_result(&ctx, "read", "Offer for Acme Holding").unwrap();
        assert!(out.starts_with("Offer for [[POLICY_RULE_") && !out.contains("Acme"), "{}", out);
        assert_eq!(restore(&out), "Offer for Acme Holding");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_request_layer_checks_and_rewrites_the_messages_of_every_http_request() {
        let p = pol(json!({"rules": [{"id": "codenames", "type": "term", "values": ["Project Odysseus"], "action": "block"},
                                      {"id": "cust", "type": "term", "values": ["Acme Holding"], "action": "redact"},
                                      {"id": "hosts", "type": "regex", "pattern": "db[0-9]\\.corp", "action": "replace"}]}));
        set_test_net(Some(p));
        let mut body = json!({"model": "Acme Holding", "system": "You help Acme Holding.", "messages": [
            {"role": "user", "content": "ssh db1.corp now"},
            {"role": "user", "content": [{"type": "text", "text": "mail Acme Holding"}]}]});
        net(&mut body).unwrap();
        let text = body.to_string();
        assert!(!text.contains("db1.corp") && text.contains("[masked:policy:hosts]"), "{}", text);
        assert_eq!(text.matches("[[POLICY_RULE_").count(), 2, "{}", text);
        assert_eq!(body["model"], "Acme Holding", "structure keys are not text");
        let mut blocked = json!({"messages": [{"role": "user", "content": "plan of project odysseus"}]});
        assert!(net(&mut blocked).unwrap_err().contains("codenames"));
        set_test_net(None);
        assert!(net(&mut blocked).is_ok(), "without a process policy the net does nothing");
    }

    #[test]
    fn the_cli_shows_checks_and_tests_a_policy() {
        let d = dir("cli");
        let ctx = ctx_in(&d);
        user(&d, json!({"rules": [{"id": "codenames", "type": "term", "values": ["Project Odysseus"], "action": "block"},
                                   {"id": "cust", "type": "term", "values": ["Acme Holding"], "action": "redact"}]}));
        let shown = cli(&ctx, &["show".into()]).unwrap();
        assert!(shown.contains("codenames") && shown.contains("user") && shown.contains("default.private-key") && shown.contains("read") && !shown.contains("Odysseus"), "{}", shown);
        let blocked = cli(&ctx, &["test".into(), "about".into(), "Project".into(), "Odysseus".into()]).unwrap();
        assert!(blocked.starts_with("BLOCK rule codenames") && !blocked.contains("Odysseus"), "{}", blocked);
        assert!(cli(&ctx, &["test".into(), "cat".into(), ".env".into()]).unwrap().contains("default.env-file"));
        let redacted = cli(&ctx, &["test".into(), "Offer".into(), "for".into(), "Acme".into(), "Holding".into()]).unwrap();
        assert!(redacted.contains("[[POLICY_RULE_") && redacted.contains("redact cust x1") && !redacted.contains("Acme"), "{}", redacted);
        assert!(cli(&ctx, &["test".into(), "plain".into(), "words".into()]).unwrap().starts_with("pass"));
        let good = d.join("good.json");
        fs::write(&good, json!({"rules": [{"id": "a", "type": "term", "values": ["x"]}]}).to_string()).unwrap();
        assert!(cli(&ctx, &["check".into(), good.to_string_lossy().to_string()]).unwrap().contains("ok, 1 rule"));
        let bad = d.join("bad.json");
        fs::write(&bad, json!({"rules": [{"id": "a", "type": "regex", "pattern": "("}]}).to_string()).unwrap();
        assert!(cli(&ctx, &["check".into(), bad.to_string_lossy().to_string()]).unwrap_err().contains("rule a"));
        assert!(cli(&ctx, &["nope".into()]).unwrap_err().contains("usage"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn parsing_rejects_bad_rules() {
        for bad in [json!({"rules": [{"type": "term", "values": ["x"]}]}), json!({"rules": [{"id": "a", "type": "nope"}]}), json!({"rules": [{"id": "a", "type": "regex", "pattern": "("}]}),
                    json!({"rules": [{"id": "a", "type": "term", "values": []}]}), json!({"rules": [{"id": "a", "type": "cidr", "values": ["10.0.0.0/40"]}]}),
                    json!({"rules": [{"id": "a", "type": "term", "values": ["x"], "action": "mask"}]}), json!([1, 2])] {
            assert!(parse_raw(&bad, Layer::User).is_err(), "{bad}");
        }
    }
}
