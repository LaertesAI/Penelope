//! What the guard team measures in two states of a repository. Everything here is code: no model, no network, nothing is
//! written. `guardteam.rs` runs the measurements and hands only the differences to a model.

use crate::i18n::{pick, Lang};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// Growth of one prompt or tool list over the accepted version that counts as a finding, in characters (about 140
/// tokens). A system prompt and a tool list go out with every model call, so a paragraph costs on every turn. A changed
/// rule line is 100 to 300 characters and stays below it; a new block of rules does not. The comparison is against the
/// accepted version, so several small growths add up and are reported once they pass it.
pub const GROWTH_CHARS: i64 = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Attention,
    Breaking,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Breaking,
    Costs,
    Breakouts,
    Rules,
}

impl Role {
    pub const ALL: [Role; 4] = [Role::Breaking, Role::Costs, Role::Breakouts, Role::Rules];

    pub fn blob(self) -> &'static str {
        match self {
            Role::Breaking => "guard-breaking",
            Role::Costs => "guard-costs",
            Role::Breakouts => "guard-breakouts",
            Role::Rules => "guard-rules",
        }
    }

    pub fn title(self, lang: Lang) -> &'static str {
        match self {
            Role::Breaking => pick(lang, "Breaking changes", "Brüche", "Rupturas"),
            Role::Costs => pick(lang, "Costs", "Kosten", "Costes"),
            Role::Breakouts => pick(lang, "Breakouts", "Ausbrüche", "Fugas"),
            Role::Rules => pick(lang, "Guidelines", "Richtlinien", "Directrices"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub role: Role,
    pub severity: Severity,
    /// What is measured, for merging duplicates: the same key in the same file is one finding.
    pub key: String,
    pub file: String,
    pub line: usize,
    pub text: String,
    /// A guard or a duty lost a check: this raises the alarm.
    pub weakened: bool,
}

/// The text files of one state, by path with `/`.
pub type Tree = BTreeMap<String, String>;

const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".venv", "dist", "vendor", ".penelope", "gen"];
const KINDS: &[&str] = &["rs", "js", "mjs", "json", "html", "toml"];
const MAX_FILE: u64 = 2_000_000;

/// Reads the source files below `dir`. Links are not followed: a repository must not point the reader elsewhere.
pub fn read_tree(dir: &Path) -> Tree {
    let mut out = Tree::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(d) = open.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let path = e.path();
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            let name = e.file_name().to_string_lossy().to_string();
            if meta.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) {
                    open.push(path);
                }
            } else if meta.is_file() && meta.len() <= MAX_FILE && path.extension().and_then(|x| x.to_str()).is_some_and(|x| KINDS.contains(&x)) {
                if let (Ok(rel), Ok(text)) = (path.strip_prefix(dir), fs::read_to_string(&path)) {
                    out.insert(rel.to_string_lossy().replace('\\', "/"), text);
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------------
// Reading Rust source
// ---------------------------------------------------------------------------------------------------------------------

/// A Rust file without its test module: `code` has comments and string contents blanked (same byte positions), `lits`
/// holds each string literal with the position of its opening quote.
pub struct Source {
    pub code: String,
    pub lits: Vec<(usize, usize, String)>,
    raw: String,
}

impl Source {
    pub fn parse(text: &str) -> Source {
        let cut = test_start(text).unwrap_or(text.len());
        let raw = text[..cut].to_string();
        let b = raw.as_bytes();
        let mut code = b.to_vec();
        let mut lits = Vec::new();
        let blank = |code: &mut Vec<u8>, from: usize, to: usize| {
            for c in code.iter_mut().take(to).skip(from) {
                if *c != b'\n' {
                    *c = b' ';
                }
            }
        };
        let mut i = 0;
        while i < b.len() {
            if b[i..].starts_with(b"//") {
                let end = raw[i..].find('\n').map_or(b.len(), |n| i + n);
                blank(&mut code, i, end);
                i = end;
            } else if b[i..].starts_with(b"/*") {
                let end = raw[i + 2..].find("*/").map_or(b.len(), |n| i + n + 4);
                blank(&mut code, i, end);
                i = end;
            } else if b[i] == b'r' && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_') || b[i - 1] == b'b') && {
                let hashes = b[i + 1..].iter().take_while(|c| **c == b'#').count();
                b.get(i + 1 + hashes) == Some(&b'"')
            } {
                let hashes = b[i + 1..].iter().take_while(|c| **c == b'#').count();
                let start = i + 2 + hashes;
                let close = format!("\"{}", "#".repeat(hashes));
                let end = raw[start..].find(&close).map_or(b.len(), |n| start + n);
                lits.push((start - 1, line_of(&raw, i), raw[start..end].to_string()));
                blank(&mut code, start, end);
                i = (end + close.len()).min(b.len());
            } else if b[i] == b'"' {
                let start = i + 1;
                let mut j = start;
                while j < b.len() && b[j] != b'"' {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                let end = j.min(b.len());
                lits.push((i, line_of(&raw, i), String::from_utf8_lossy(&b[start..end]).into_owned()));
                blank(&mut code, start, end);
                i = end + 1;
            } else if b[i] == b'\'' {
                // A char literal ('"', '\n'); a lifetime has no closing quote near it.
                let end = if b.get(i + 1) == Some(&b'\\') { raw[(i + 3).min(b.len())..].find('\'').map(|n| i + 3 + n) }
                          else { raw.get(i + 1..).and_then(|r| r.chars().next()).map(|c| i + 1 + c.len_utf8()).filter(|e| b.get(*e) == Some(&b'\'')) };
                match end {
                    Some(e) => {
                        blank(&mut code, i + 1, e);
                        i = e + 1;
                    }
                    None => i += 1,
                }
            } else {
                i += 1;
            }
        }
        Source { code: String::from_utf8_lossy(&code).into_owned(), lits, raw }
    }

    /// The first literal at or after `pos`.
    fn lits_from(&self, pos: usize) -> impl Iterator<Item = &(usize, usize, String)> {
        let at = self.lits.partition_point(|l| l.0 < pos);
        self.lits[at..].iter()
    }

    /// The end of the block that the first `{` or `[` at or after `from` opens.
    fn block_end(&self, from: usize) -> Option<(usize, usize)> {
        let b = self.code.as_bytes();
        let start = (from..b.len()).find(|i| matches!(b[*i], b'{' | b'['))?;
        let (open, close) = if b[start] == b'{' { (b'{', b'}') } else { (b'[', b']') };
        let mut depth = 0;
        for (i, c) in b.iter().enumerate().skip(start) {
            if *c == open {
                depth += 1;
            } else if *c == close {
                depth -= 1;
                if depth == 0 {
                    return Some((start, i));
                }
            }
        }
        None
    }
}

fn test_start(text: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(at) = text[from..].find("#[cfg(test)]") {
        let pos = from + at;
        let next = text[pos..].lines().skip(1).find(|l| !l.trim_start().starts_with("#["));
        if text[..pos].ends_with('\n') && next.is_some_and(|l| (l.starts_with("mod ") || l.starts_with("pub mod ") || l.starts_with("pub(crate) mod ")) && l.trim_end().ends_with('{')) {
            return Some(pos);
        }
        from = pos + 1;
    }
    None
}

fn line_of(text: &str, pos: usize) -> usize {
    text.as_bytes()[..pos.min(text.len())].iter().filter(|c| **c == b'\n').count() + 1
}

/// One state, its Rust files parsed once.
pub struct State {
    pub tree: Tree,
    pub rust: BTreeMap<String, Source>,
}

impl State {
    pub fn new(tree: Tree) -> State {
        let rust = tree.iter().filter(|(p, _)| p.ends_with(".rs") && !p.ends_with("_bench.rs") && !p.contains("/tests/") && !p.starts_with("tests/"))
            .map(|(p, t)| (p.clone(), Source::parse(t))).collect();
        State { tree, rust }
    }

    pub fn load(dir: &Path) -> State {
        State::new(read_tree(dir))
    }

    /// Where `needle` stands in product code: (file, line). Rust without comments and tests; other files whole.
    fn hits(&self, suffix: &str, needle: &str) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        for (path, text) in &self.tree {
            let in_scope = if suffix.ends_with('/') { path.starts_with(suffix) || path.contains(&format!("/{}", suffix)) } else { path.ends_with(suffix) };
            if !in_scope || path.contains(".test.") || path.ends_with("guardscan.rs") {
                continue;
            }
            // Rust is searched without comments and tests; a needle that is a string literal is still found there.
            let body = match self.rust.get(path) {
                Some(s) => without_comments(&s.raw),
                None if path.ends_with(".rs") => continue,
                None => text.clone(),
            };
            out.extend(body.match_indices(needle).map(|(at, _)| (path.clone(), line_of(&body, at))));
        }
        out
    }
}

fn without_comments(raw: &str) -> String {
    raw.lines().map(|l| if l.trim_start().starts_with("//") { "" } else { l }).collect::<Vec<_>>().join("\n")
}

// ---------------------------------------------------------------------------------------------------------------------
// a. Breaking changes
// ---------------------------------------------------------------------------------------------------------------------

fn is_cli(path: &str) -> bool {
    path.starts_with("cli/src/") || path.contains("/cli/src/")
}

/// Flags and command words the CLI reads: word -> (uses, first file, line).
fn cli_words(s: &State) -> (BTreeMap<String, (usize, String, usize)>, BTreeMap<String, (usize, String, usize)>) {
    let mut flags = BTreeMap::new();
    let mut commands = BTreeMap::new();
    for (path, src) in s.rust.iter().filter(|(p, _)| is_cli(p)) {
        for (pos, line, text) in &src.lits {
            let word = |t: &str| !t.is_empty() && t.len() <= 40 && t.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
            let map = if text.strip_prefix("--").is_some_and(|r| word(r) && !r.starts_with('-')) {
                &mut flags
            } else if word(text) && !text.starts_with('-') {
                let after = src.code.get(pos + text.len() + 2..).unwrap_or("").trim_start();
                let before = src.code[..*pos].trim_end();
                if !(after.starts_with("=>") || (after.starts_with('|') && !after.starts_with("||")) || before.ends_with("Some(")) {
                    continue;
                }
                &mut commands
            } else {
                continue;
            };
            map.entry(text.clone()).or_insert((0, path.clone(), *line)).0 += 1;
        }
    }
    (flags, commands)
}

/// name -> (required, properties, chars of the entry, file, line)
pub struct ToolDef {
    pub required: BTreeSet<String>,
    pub properties: BTreeSet<String>,
    pub chars: usize,
    pub file: String,
    pub line: usize,
}

pub fn tools(s: &State) -> BTreeMap<String, ToolDef> {
    let mut out = BTreeMap::new();
    for (path, src) in &s.rust {
        for (at, _) in src.code.match_indices("Tool {") {
            let Some((open, end)) = src.block_end(at) else { continue };
            let lits: Vec<&(usize, usize, String)> = src.lits_from(open).take_while(|l| l.0 < end).collect();
            if lits.len() < 3 {
                continue;
            }
            let schema: Value = serde_json::from_str(&lits[lits.len() - 1].2).unwrap_or(Value::Null);
            if schema["type"] != "object" {
                continue;
            }
            out.insert(lits[0].2.clone(), ToolDef {
                required: schema["required"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect(),
                properties: schema["properties"].as_object().into_iter().flatten().map(|(k, _)| k.clone()).collect(),
                chars: lits.iter().map(|l| l.2.chars().count()).sum(),
                file: path.clone(),
                line: lits[0].1,
            });
        }
    }
    out
}

/// `cfg["a"]["b"]` chains the code reads: "a.b" -> (file, line).
fn config_keys(s: &State) -> BTreeMap<String, (String, usize)> {
    let mut out = BTreeMap::new();
    for (path, src) in &s.rust {
        for (at, _) in src.raw.match_indices("cfg[\"") {
            let mut rest = &src.raw[at + 3..];
            let mut keys = Vec::new();
            while let Some(r) = rest.strip_prefix("[\"") {
                let Some(end) = r.find("\"]") else { break };
                keys.push(&r[..end]);
                rest = &r[end + 2..];
            }
            // Keys with a leading _ live only inside one process.
            if keys.first().is_some_and(|k| !k.starts_with('_')) {
                out.entry(keys.join(".")).or_insert((path.clone(), line_of(&src.raw, at)));
            }
        }
    }
    out
}

/// "Struct.field" of every struct that is read back from a file -> (needs a value, file, line).
fn stored_fields(s: &State) -> (BTreeSet<String>, BTreeMap<String, (bool, String, usize)>) {
    let mut structs = BTreeSet::new();
    let mut fields = BTreeMap::new();
    for (path, src) in &s.rust {
        let lines: Vec<&str> = src.raw.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            if !(lines[i].trim_start().starts_with("#[derive(") && lines[i].contains("Deserialize")) {
                i += 1;
                continue;
            }
            let mut all_default = false;
            i += 1;
            while i < lines.len() && (lines[i].trim_start().starts_with("#[") || lines[i].trim_start().starts_with("//")) {
                all_default |= lines[i].contains("serde(default") || lines[i].contains(", default");
                i += 1;
            }
            let Some(head) = lines.get(i) else { break };
            let Some(name) = head.split("struct ").nth(1).map(|r| r.split(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or("")) else { continue };
            if !head.trim_end().ends_with('{') {
                continue;
            }
            structs.insert(name.to_string());
            let indent = head.len() - head.trim_start().len();
            let mut attr_default = false;
            i += 1;
            while i < lines.len() && !(lines[i].trim() == "}" && lines[i].len() - lines[i].trim_start().len() == indent) {
                let t = lines[i].trim();
                if t.starts_with("#[") {
                    attr_default |= t.contains("default") || t.contains("skip");
                } else if !t.starts_with("//") {
                    let t = t.strip_prefix("pub(crate) ").or_else(|| t.strip_prefix("pub ")).unwrap_or(t);
                    if let Some((field, kind)) = t.split_once(": ") {
                        if field.chars().all(|c| c.is_alphanumeric() || c == '_') {
                            let needed = !all_default && !attr_default && !kind.starts_with("Option<");
                            fields.insert(format!("{}.{}", name, field), (needed, path.clone(), i + 1));
                        }
                    }
                    attr_default = false;
                }
                i += 1;
            }
        }
    }
    (structs, fields)
}

fn tauri_commands(s: &State) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for src in s.rust.values() {
        for (at, _) in src.code.match_indices("#[tauri::command") {
            if let Some(rest) = src.code[at..].split_once("fn ").map(|(_, r)| r) {
                out.insert(rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect());
            }
        }
    }
    out
}

fn ui_files(s: &State) -> impl Iterator<Item = (&String, &String)> {
    s.tree.iter().filter(|(p, _)| (p.ends_with(".js") || p.ends_with(".html")) && (p.starts_with("ui/") || p.contains("/ui/")) && !p.contains(".test."))
}

/// The arguments of calls like `name("value"` in a text, with their line.
fn quoted_after<'a>(text: &'a str, opener: &str) -> Vec<(&'a str, usize)> {
    let mut out = Vec::new();
    for (at, _) in text.match_indices(opener) {
        // `format(`, `callback(` and the like are other functions.
        if opener.starts_with(char::is_alphabetic) && text[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_') {
            continue;
        }
        let rest = &text[at + opener.len()..];
        let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else { continue };
        if let Some(end) = rest[1..].find(quote).filter(|e| *e > 0 && *e < 80) {
            out.push((&rest[1..1 + end], line_of(text, at)));
        }
    }
    out
}

/// Commands the window calls that no `#[tauri::command]` defines.
fn missing_commands(s: &State) -> BTreeMap<String, (String, usize)> {
    let have = tauri_commands(s);
    let mut out = BTreeMap::new();
    if have.is_empty() {
        return out;
    }
    for (path, text) in ui_files(s) {
        for opener in ["invoke(", "call("] {
            for (name, line) in quoted_after(text, opener) {
                if name.contains('_') && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') && !have.contains(name) {
                    out.entry(name.to_string()).or_insert((path.clone(), line));
                }
            }
        }
    }
    out
}

/// Locale keys that are used or listed and have no value: "file: key" -> (file, line).
fn missing_keys(s: &State) -> BTreeMap<String, (String, usize)> {
    let mut out = BTreeMap::new();
    let locales: BTreeMap<&str, Value> = s.tree.iter().filter(|(p, _)| p.contains("ui/locales/") && p.ends_with(".json"))
        .filter_map(|(p, t)| Some((p.as_str(), serde_json::from_str(t).ok()?))).collect();
    let Some((en_path, en)) = locales.iter().find(|(p, _)| p.ends_with("/en.json")) else { return out };
    let tables: String = s.tree.iter().filter(|(p, _)| p.ends_with("ui/i18n.js")).map(|(_, t)| t.as_str()).collect();
    for (path, text) in ui_files(s) {
        for (key, line) in quoted_after(text, "t(").into_iter().chain(quoted_after(text, "data-i18n=")) {
            let dotted = key.contains('.') && !key.ends_with('.') && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
            if dotted && en["keys"].get(key).is_none() && !tables.contains(&format!("\"{}\":", key)) && !tables.contains(&format!("'{}':", key)) {
                out.entry(format!("{}: {}", en_path, key)).or_insert((path.clone(), line));
            }
        }
    }
    for (path, v) in &locales {
        if path == en_path {
            continue;
        }
        for section in ["keys", "text"] {
            for (key, _) in en[section].as_object().into_iter().flatten() {
                if v[section].get(key).is_none() {
                    out.entry(format!("{}: {}", path, key)).or_insert((path.to_string(), 1));
                }
            }
        }
    }
    out
}

fn finding(role: Role, severity: Severity, key: String, file: &str, line: usize, text: String) -> Finding {
    Finding { role, severity, key, file: file.to_string(), line, text, weakened: false }
}

pub fn breaking(lang: Lang, base: &State, head: &State) -> Vec<Finding> {
    use Severity::{Attention, Breaking};
    let mut out = Vec::new();
    let mut add = |sev, key: String, file: &str, line, text| out.push(finding(Role::Breaking, sev, key, file, line, text));

    let (flags, commands) = cli_words(base);
    let (new_flags, new_commands) = cli_words(head);
    for (flag, (uses, file, line)) in &flags {
        match new_flags.get(flag) {
            None => add(Breaking, format!("flag {flag}"), file, *line, pick(lang, format!("CLI flag {flag} removed"), format!("CLI-Flag {flag} entfernt"), format!("Opción {flag} eliminada"))),
            Some(n) if n.0 < *uses => add(Attention, format!("flag {flag}"), file, *line,
                pick(lang, format!("CLI flag {flag} read in {} places, before {}", n.0, uses), format!("CLI-Flag {flag} an {} Stellen gelesen, vorher {}", n.0, uses), format!("Opción {flag} leída en {} sitios, antes {}", n.0, uses))),
            _ => {}
        }
    }
    for (cmd, (_, file, line)) in &commands {
        if !new_commands.contains_key(cmd) && !head.rust.iter().any(|(p, s)| is_cli(p) && s.lits.iter().any(|l| &l.2 == cmd)) {
            add(Breaking, format!("command {cmd}"), file, *line, pick(lang, format!("CLI command word '{cmd}' removed"), format!("CLI-Befehlswort '{cmd}' entfernt"), format!("Palabra de comando '{cmd}' eliminada")));
        }
    }

    let (old_tools, now_tools) = (tools(base), tools(head));
    for (name, t) in &old_tools {
        let Some(n) = now_tools.get(name) else {
            add(Breaking, format!("tool {name}"), &t.file, t.line, pick(lang, format!("Tool {name} removed or renamed"), format!("Werkzeug {name} entfernt oder umbenannt"), format!("Herramienta {name} eliminada o renombrada")));
            continue;
        };
        for field in n.required.difference(&t.required) {
            add(Breaking, format!("tool {name} requires {field}"), &n.file, n.line, pick(lang, format!("Tool {name} now requires '{field}'"), format!("Werkzeug {name} verlangt jetzt '{field}'"), format!("La herramienta {name} ahora exige '{field}'")));
        }
        for field in t.properties.difference(&n.properties) {
            add(Breaking, format!("tool {name} field {field}"), &n.file, n.line, pick(lang, format!("Tool {name} lost the argument '{field}'"), format!("Werkzeug {name} hat das Argument '{field}' verloren"), format!("La herramienta {name} perdió el argumento '{field}'")));
        }
    }

    let now_keys = config_keys(head);
    for (key, (file, line)) in config_keys(base) {
        let leaf = key.rsplit('.').next().unwrap_or(&key);
        if !now_keys.contains_key(&key) && !head.rust.values().any(|s| s.lits.iter().any(|l| l.2 == leaf)) {
            add(Breaking, format!("config {key}"), &file, line, pick(lang, format!("Config key {key} is read nowhere any more"), format!("Config-Schlüssel {key} wird nirgends mehr gelesen"), format!("La clave de configuración {key} ya no se lee")));
        }
    }

    let (_, old_fields) = stored_fields(base);
    let (structs, now_fields) = stored_fields(head);
    let (old_structs, _) = stored_fields(base);
    for (name, (_, file, line)) in &old_fields {
        let owner = name.split('.').next().unwrap_or("");
        if structs.contains(owner) && !now_fields.contains_key(name) {
            add(Attention, format!("stored {name}"), file, *line, pick(lang, format!("Stored field {name} removed or renamed"), format!("Gespeichertes Feld {name} entfernt oder umbenannt"), format!("Campo guardado {name} eliminado o renombrado")));
        }
    }
    for (name, (needed, file, line)) in &now_fields {
        if *needed && !old_fields.contains_key(name) && old_structs.contains(name.split('.').next().unwrap_or("")) {
            add(Breaking, format!("stored {name}"), file, *line, pick(lang, format!("New stored field {name} without a default: old files do not load"), format!("Neues gespeichertes Feld {name} ohne Vorgabe: alte Dateien laden nicht"), format!("Campo nuevo {name} sin valor por defecto: los archivos antiguos no cargan")));
        }
    }

    let before = missing_commands(base);
    for (name, (file, line)) in missing_commands(head) {
        if !before.contains_key(&name) {
            add(Breaking, format!("tauri {name}"), &file, line, pick(lang, format!("The window calls {name}, no Tauri command has that name"), format!("Das Fenster ruft {name} auf, kein Tauri-Befehl heißt so"), format!("La ventana llama a {name} y ningún comando Tauri se llama así")));
        }
    }
    let before = missing_keys(base);
    let new: Vec<(String, (String, usize))> = missing_keys(head).into_iter().filter(|(k, _)| !before.contains_key(k)).collect();
    for (key, (file, line)) in new.iter().take(8) {
        add(Attention, format!("locale {key}"), file, *line, pick(lang, format!("Locale key missing ({key})"), format!("Sprachschlüssel fehlt ({key})"), format!("Falta la clave de idioma ({key})")));
    }
    if new.len() > 8 {
        add(Attention, "locale more".into(), "ui/locales", 1, pick(lang, format!("{} more missing locale keys", new.len() - 8), format!("{} weitere fehlende Sprachschlüssel", new.len() - 8), format!("{} claves de idioma más", new.len() - 8)));
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------------
// b. Costs
// ---------------------------------------------------------------------------------------------------------------------

/// name -> (chars, file, line). Prompts are the string literals of functions and constants named like a rule or prompt.
pub fn sizes(s: &State) -> BTreeMap<String, (i64, String, usize)> {
    let mut out: BTreeMap<String, (i64, String, usize)> = BTreeMap::new();
    let prompt_like = |name: &str| {
        let n = name.to_ascii_lowercase();
        n.ends_with("rules") || n.ends_with("rule") || n.ends_with("prompt") || n == "rules_for" || n.ends_with("_hint")
    };
    for (path, src) in &s.rust {
        for opener in ["fn ", "const "] {
            for (at, _) in src.code.match_indices(opener) {
                let name: String = src.code[at + opener.len()..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                if !prompt_like(&name) {
                    continue;
                }
                let (from, to) = if opener == "fn " {
                    // A declaration without a body ends at its semicolon.
                    let Some(brace) = src.code[at..].find(['{', ';']).map(|n| at + n).filter(|i| src.code.as_bytes()[*i] == b'{') else { continue };
                    let Some(block) = src.block_end(brace) else { continue };
                    block
                } else {
                    let Some(end) = src.code[at..].find(';').map(|n| at + n) else { continue };
                    (at, end)
                };
                let chars: usize = src.lits_from(from).take_while(|l| l.0 < to).map(|l| l.2.chars().count()).sum();
                if chars >= 40 {
                    let file = path.rsplit('/').next().unwrap_or(path);
                    let e = out.entry(format!("prompt {}::{}", file, name)).or_insert((0, path.clone(), line_of(&src.raw, at)));
                    e.0 += chars as i64;
                }
            }
        }
    }
    let defs = tools(s);
    if let Some(first) = defs.values().next() {
        let total: i64 = defs.values().map(|t| t.chars as i64).sum();
        out.insert("tools lead".into(), (total, first.file.clone(), 1));
    }
    for (path, src) in s.rust.iter().filter(|(p, _)| p.ends_with("route.rs")) {
        let Some(at) = src.code.find("fn allowed_for") else { continue };
        let Some((from, to)) = src.block_end(at) else { continue };
        for (pos, line, role) in src.lits_from(from).take_while(|l| l.0 < to) {
            if !src.code[pos + role.len() + 2..].trim_start().starts_with("=> &[") {
                continue;
            }
            let Some((open, end)) = src.block_end(pos + role.len() + 2) else { continue };
            let chars = src.lits_from(open).take_while(|l| l.0 < end).filter_map(|l| defs.get(&l.2)).map(|t| t.chars as i64).sum();
            out.insert(format!("tools {role}"), (chars, path.clone(), *line));
        }
    }
    out
}

/// Default models with their prices: the rows `("model", [strong,] input, output, ...)` and the models the config names.
fn prices(s: &State) -> BTreeMap<String, (String, String, usize)> {
    let mut out = BTreeMap::new();
    for (path, src) in s.rust.iter().filter(|(p, _)| ["workers.rs", "providers.rs", "cost.rs", "config.rs"].iter().any(|f| p.ends_with(f))) {
        for (pos, line, name) in &src.lits {
            let row = &src.code[pos + name.len() + 2..];
            if src.code[..*pos].ends_with('(') && row.starts_with(',') {
                let numbers: Vec<&str> = row.split(')').next().unwrap_or("").split(',').map(str::trim).filter(|n| n.parse::<f64>().is_ok()).take(2).collect();
                if numbers.len() == 2 && name.contains(['-', '.']) {
                    out.insert(format!("price {name}"), (numbers.join(" / "), path.clone(), *line));
                }
            } else if src.code[..*pos].trim_end().ends_with(':') && src.lits.iter().rev().find(|l| l.0 < *pos).is_some_and(|l| l.2 == "model") {
                out.insert(format!("default model {name}"), (name.clone(), path.clone(), *line));
            }
        }
    }
    out
}

/// `accepted` holds the sizes of the last accepted version; a size it does not name is compared with `base`.
pub fn costs(lang: Lang, base: &State, head: &State, accepted: &BTreeMap<String, i64>) -> Vec<Finding> {
    let mut out = Vec::new();
    let old = sizes(base);
    for (name, (now, file, line)) in sizes(head) {
        let Some(before) = accepted.get(&name).copied().or_else(|| old.get(&name).map(|x| x.0)).or(Some(0)) else { continue };
        if now - before > GROWTH_CHARS {
            let text = pick(lang, format!("{name}: {before} -> {now} characters (+{}, limit {GROWTH_CHARS})", now - before),
                            format!("{name}: {before} -> {now} Zeichen (+{}, Grenze {GROWTH_CHARS})", now - before),
                            format!("{name}: {before} -> {now} caracteres (+{}, límite {GROWTH_CHARS})", now - before));
            out.push(finding(Role::Costs, Severity::Attention, format!("size {name}"), &file, line, text));
        }
    }
    let (before, after) = (prices(base), prices(head));
    for (name, (value, file, line)) in &after {
        let old = before.get(name).map(|x| x.0.as_str());
        if old == Some(value.as_str()) {
            continue;
        }
        let was = old.unwrap_or("-");
        out.push(finding(Role::Costs, Severity::Attention, name.clone(), file, *line, pick(lang, format!("{name}: {was} -> {value}"), format!("{name}: {was} -> {value}"), format!("{name}: {was} -> {value}"))));
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------------
// c. Breakouts
// ---------------------------------------------------------------------------------------------------------------------

/// The files that hold the guards. A change in one of them is always shown to the model.
pub const GUARD_FILES: &[&str] = &["gates.rs", "permissions.rs", "policy.rs", "protect.rs", "vault.rs", "pathguard.rs", "screen.rs", "webhosts.rs",
                                   "privacy.rs", "mcpapproval.rs", "license_guard.rs", "release_gate.rs", "guardteam.rs", "guardscan.rs"];
/// Calls that are a check: fewer of them in the product means a check is gone.
const CHECK_CALLS: &[&str] = &["gates::check", "policy::check", "path_refusal(", "command_refusal(", "self_call_refusal(", "permissions::scoped(",
                               "desktop_external_browser_refusal(", "can_spawn_subagents(", "scope_check(", "is_protected_path(", "is_secret_path("];

fn guard_file(path: &str) -> bool {
    GUARD_FILES.iter().any(|f| path.ends_with(&format!("/{f}")) || path == *f)
}

fn refusal_sites(src: &Source) -> usize {
    src.raw.lines().map(str::trim_start).filter(|l| !l.starts_with("//"))
        .filter(|l| ["return Err(", "\"NOT ", "Some(format!(\"NOT", "Level::Deny", "Action::Block", "return false"].iter().any(|n| l.contains(n))).count()
}

/// `const NAME: ... = [...]` string lists of a guard file.
fn lists(src: &Source) -> BTreeMap<String, (BTreeSet<String>, usize)> {
    let mut out = BTreeMap::new();
    for (at, _) in src.code.match_indices("const ") {
        let name: String = src.code[at + 6..].chars().take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_').collect();
        let Some(eq) = src.code[at..].find('=').map(|n| at + n) else { continue };
        let value = src.code[eq + 1..].trim_start();
        if name.is_empty() || !(value.starts_with('[') || value.starts_with("&[")) {
            continue;
        }
        let Some((open, end)) = src.block_end(eq) else { continue };
        out.insert(name, (src.lits_from(open).take_while(|l| l.0 < end).map(|l| l.2.clone()).collect(), line_of(&src.raw, at)));
    }
    out
}

fn hosts(s: &State) -> BTreeMap<String, (String, usize)> {
    let mut out = BTreeMap::new();
    for (path, text) in s.tree.iter().filter(|(p, _)| (p.ends_with(".rs") || p.ends_with(".js")) && !p.contains(".test.")) {
        let body = match s.rust.get(path) {
            Some(src) => without_comments(&src.raw),
            None if path.ends_with(".rs") => continue,
            None => without_comments(text),
        };
        for scheme in ["http://", "https://", "wss://", "ws://"] {
            for (at, _) in body.match_indices(scheme) {
                let host: String = body[at + scheme.len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-').collect();
                if host.contains('.') && !host.ends_with('.') && host != "127.0.0.1" && !host.ends_with(".test") && !host.contains("example") && !host.ends_with("w3.org") {
                    out.entry(host).or_insert((path.clone(), line_of(&body, at)));
                }
            }
        }
    }
    out
}

pub fn breakouts(lang: Lang, base: &State, head: &State) -> Vec<Finding> {
    use Severity::{Attention, Breaking};
    let mut out: Vec<Finding> = Vec::new();
    let weak = |key: String, file: &str, line: usize, text: String| Finding { weakened: true, ..finding(Role::Breakouts, Breaking, key, file, line, text) };
    for (path, old) in base.rust.iter().filter(|(p, _)| guard_file(p)) {
        let Some(new) = head.rust.get(path) else {
            out.push(weak(format!("guard file {path}"), path, 1, pick(lang, format!("Guard file {path} is gone"), format!("Schutzdatei {path} ist weg"), format!("El archivo de protección {path} desapareció"))));
            continue;
        };
        if base.tree.get(path) == head.tree.get(path) {
            continue;
        }
        let first = old.raw.lines().zip(new.raw.lines()).position(|(a, b)| a != b).map_or(1, |n| n + 1);
        out.push(finding(Role::Breakouts, Attention, format!("guard file {path}"), path, first, pick(lang, "Guard file changed".to_string(), "Schutzdatei geändert".to_string(), "Archivo de protección modificado".to_string())));
        let (before, after) = (refusal_sites(old), refusal_sites(new));
        if after < before {
            out.push(weak(format!("refusals {path}"), path, first, pick(lang, format!("Guard weakened: {} refusal(s) fewer ({before} -> {after})", before - after),
                format!("Schutz geschwächt: {} Verweigerung(en) weniger ({before} -> {after})", before - after), format!("Protección debilitada: {} rechazo(s) menos ({before} -> {after})", before - after))));
        }
        let now = lists(new);
        for (name, (items, line)) in lists(old) {
            let Some((new_items, new_line)) = now.get(&name) else {
                out.push(weak(format!("list {name}"), path, line, pick(lang, format!("Guard weakened: list {name} removed"), format!("Schutz geschwächt: Liste {name} entfernt"), format!("Protección debilitada: lista {name} eliminada"))));
                continue;
            };
            let allow = name.contains("SAFE") || name.contains("ALLOW");
            let lost: Vec<&String> = if allow { new_items.difference(&items).collect() } else { items.difference(new_items).collect() };
            if !lost.is_empty() {
                let shown = lost.iter().take(4).map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
                let text = if allow {
                    pick(lang, format!("Guard weakened: {name} now allows {shown}"), format!("Schutz geschwächt: {name} erlaubt jetzt {shown}"), format!("Protección debilitada: {name} ahora permite {shown}"))
                } else {
                    pick(lang, format!("Guard weakened: {name} lost {shown}"), format!("Schutz geschwächt: {name} hat {shown} verloren"), format!("Protección debilitada: {name} perdió {shown}"))
                };
                out.push(weak(format!("list {name}"), path, *new_line, text));
            }
        }
    }
    for needle in CHECK_CALLS {
        let (before, after) = (base.hits(".rs", needle), head.hits(".rs", needle));
        if after.len() < before.len() {
            let count = |v: &[(String, usize)], f: &str| v.iter().filter(|x| x.0 == f).count();
            let (file, line) = before.iter().find(|x| count(&after, &x.0) < count(&before, &x.0)).cloned().unwrap_or_default();
            let line = after.iter().find(|x| x.0 == file).map_or(line, |x| x.1);
            let name = needle.trim_end_matches('(');
            out.push(weak(format!("check {name}"), &file, line, pick(lang, format!("Check removed: {name} is called {} times, before {}", after.len(), before.len()),
                format!("Prüfung entfernt: {name} wird {} mal aufgerufen, vorher {}", after.len(), before.len()), format!("Control eliminado: {name} se llama {} veces, antes {}", after.len(), before.len()))));
        }
    }
    let starts: [(&str, &str, &str, &str); 5] = [
        ("Command::new(", "new process start", "neuer Prozessstart", "nuevo inicio de proceso"),
        ("Cmd::new(", "new process start", "neuer Prozessstart", "nuevo inicio de proceso"),
        ("env::set_var(", "new change of the environment", "neue Änderung der Umgebung", "nuevo cambio del entorno"),
        ("env::remove_var(", "new change of the environment", "neue Änderung der Umgebung", "nuevo cambio del entorno"),
        ("unsafe {", "new unsafe block", "neuer unsafe-Block", "nuevo bloque unsafe"),
    ];
    for (needle, en, de, es) in starts {
        let before = base.hits(".rs", needle);
        let after = head.hits(".rs", needle);
        let mut files: Vec<&str> = after.iter().map(|x| x.0.as_str()).collect();
        files.dedup();
        // A call that moved between files is not new: the total has to grow.
        if after.len() <= before.len() {
            continue;
        }
        for file in files {
            let count = |v: &[(String, usize)]| v.iter().filter(|x| x.0 == file).count();
            if count(&after) > count(&before) {
                let line = after.iter().filter(|x| x.0 == file).last().map_or(1, |x| x.1);
                out.push(finding(Role::Breakouts, Attention, format!("{needle} {file}"), file, line, pick(lang, en, de, es).to_string()));
            }
        }
    }
    let known = hosts(base);
    for (host, (file, line)) in hosts(head) {
        if !known.contains_key(&host) {
            out.push(finding(Role::Breakouts, Attention, format!("host {host}"), &file, line, pick(lang, format!("New network target {host}"), format!("Neues Netzziel {host}"), format!("Nuevo destino de red {host}"))));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------------
// d. Guidelines
// ---------------------------------------------------------------------------------------------------------------------

/// A duty and the places in the product that keep it: (file or folder, text). Fewer of them is a finding.
///
/// Article numbers were read on 2026-12-25 on https://ai-act-service-desk.ec.europa.eu (Regulation (EU) 2024/1689):
/// Art. 50(1) people are informed that they interact with an AI system, Art. 50(2) generated output is marked,
/// Art. 14(4)(e) a stop function (that article binds high-risk systems only; here it is a design rule). The other
/// duties are promises of this repository (docs/PERMISSIONS.md, docs/RECORDER.md, README).
struct Duty {
    id: &'static str,
    en: &'static str,
    de: &'static str,
    es: &'static str,
    hard: bool,
    anchors: &'static [(&'static str, &'static str)],
}

const DUTIES: &[Duty] = &[
    Duty { id: "label", en: "AI output is labelled (AI Act Art. 50(1), 50(2))", de: "KI-Ausgaben sind gekennzeichnet (KI-Verordnung Art. 50 Abs. 1, 2)", es: "La salida de IA está señalada (Reglamento de IA art. 50.1, 50.2)",
           hard: false, anchors: &[("guardian.rs", "Automatic review of"), ("guardian.rs", "BOT_NAME"), ("guardteam.rs", "AI_NOTE")] },
    Duty { id: "stop", en: "The person can stop everything (cf. AI Act Art. 14(4)(e))", de: "Die Person kann alles anhalten (vgl. KI-Verordnung Art. 14 Abs. 4 e)", es: "La persona puede detenerlo todo (cf. Reglamento de IA art. 14.4.e)",
           hard: true, anchors: &[("blobtasks.rs", "pub fn stop("), ("blobservice.rs", "switch_off("), ("ui/", "btn-stop"), ("ui/", "ad.stop")] },
    Duty { id: "approval", en: "Payments, messages and deletion wait for a yes", de: "Zahlungen, Nachrichten und Löschen warten auf ein Ja", es: "Pagos, mensajes y borrados esperan un sí",
           hard: true, anchors: &[("screen.rs", "payment_like("), ("screen.rs", "payment_like_risk("), ("gates.rs", "\"network_send\""), ("agents.rs", "mail_access("),
                                  ("tools.rs", "ask_person("), ("src-tauri/", "approval_answer")] },
    Duty { id: "mask", en: "Secrets are masked", de: "Geheimnisse werden maskiert", es: "Los secretos se ocultan",
           hard: true, anchors: &[(".rs", "privacy::mask("), ("tools.rs", "guard_answer(")] },
    Duty { id: "log", en: "Agent actions are logged", de: "Aktionen der Agenten werden protokolliert", es: "Las acciones de los agentes quedan registradas",
           hard: true, anchors: &[(".rs", "recorder::"), ("gates.rs", "record(ctx, risk.class")] },
];

pub fn guidelines(lang: Lang, base: &State, head: &State) -> Vec<Finding> {
    let mut out = Vec::new();
    for d in DUTIES {
        for (suffix, needle) in d.anchors {
            let (before, after) = (base.hits(suffix, needle), head.hits(suffix, needle));
            if after.len() >= before.len() {
                continue;
            }
            let count = |v: &[(String, usize)], f: &str| v.iter().filter(|x| x.0 == f).count();
            let (file, line) = before.iter().find(|x| count(&after, &x.0) < count(&before, &x.0)).cloned().unwrap_or_default();
            let line = after.iter().find(|x| x.0 == file).map_or(line, |x| x.1);
            let duty = pick(lang, d.en, d.de, d.es);
            let text = format!("{duty}: {needle} {} -> {}", before.len(), after.len());
            let severity = if d.hard { Severity::Breaking } else { Severity::Attention };
            out.push(Finding { weakened: d.hard, ..finding(Role::Rules, severity, format!("duty {} {needle}", d.id), &file, line, text) });
        }
    }
    // No user data goes into training: a new line that sends something for training is shown.
    for (path, text) in head.tree.iter().filter(|(p, _)| (p.ends_with(".rs") || p.ends_with(".js")) && !p.contains(".test.") && !p.ends_with("guardscan.rs")) {
        let old = base.tree.get(path).map(String::as_str).unwrap_or("");
        if old == text {
            continue;
        }
        let had: BTreeSet<&str> = old.lines().map(str::trim).collect();
        for (n, line) in text.lines().enumerate() {
            let low = line.to_lowercase();
            if !had.contains(line.trim()) && !low.trim_start().starts_with("//") && low.contains("training") && ["http", "upload", "post(", "send("].iter().any(|w| low.contains(w)) {
                out.push(finding(Role::Rules, Severity::Attention, format!("training {path}"), path, n + 1,
                    pick(lang, "A new line names training and sends data", "Eine neue Zeile nennt Training und verschickt Daten", "Una línea nueva menciona entrenamiento y envía datos").to_string()));
                break;
            }
        }
    }
    out
}
