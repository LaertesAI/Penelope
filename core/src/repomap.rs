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
#[cfg(test)]
thread_local! {
    /// Folders the last walk of this thread opened, for the test of the file limit.
    static VISITED_DIRS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A file extension and the marker that opens a definition line, shared with
/// the `outline` tool (`OPENERS` in `files.rs` plus classes and interfaces).
fn opener_for(ext: &str) -> Option<&'static [&'static str]> {
    match ext {
        "rs" => Some(&[
            "fn ", "async fn ", "struct ", "enum ", "trait ", "impl ", "mod ", "type ",
            "pub fn ", "pub async fn ", "pub(crate) fn ", "pub(crate) async fn ",
            "pub struct ", "pub(crate) struct ", "pub enum ", "pub trait ", "pub type ",
        ]),
        "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => Some(&[
            "function ", "async function ", "class ", "interface ", "type ", "enum ",
            "export function ", "export async function ", "export default function ",
            "export default async function ", "export class ", "export default class ",
            "export const ", "export interface ", "export type ", "const ",
            "public ", "private ", "protected ",
        ]),
        "java" => Some(&[
            "class ", "interface ", "enum ", "record ",
            "public ", "private ", "protected ", "abstract ", "final ", "static ",
        ]),
        "kt" | "kts" => Some(&[
            "class ", "interface ", "object ", "enum ", "data class ", "sealed class ",
            "fun ", "suspend fun ",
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
    // Fallback used for non-Rust/Python/JS/TS languages (Java, Kotlin, Go, Markdown)
    text.lines()
        .enumerate()
        .filter(|(_, l)| {
            let t = l.trim_start();
            let indent = l.len() - t.len();
            if indent > 8 {
                return false;
            }
            openers.iter().any(|o| t.starts_with(o))
        })
        .map(|(i, l)| (i as u64 + 1, l.trim_end().chars().take(160).collect()))
        .collect()
}

fn push_ref(out: &mut Vec<String>, s: String) {
    let s = s.trim().trim_matches(|c| matches!(c, '.' | '/' | ':')).to_string();
    if !s.is_empty() && s.len() < 120 && !out.contains(&s) && out.len() < 60 {
        out.push(s);
    }
}

fn push_unique_capped(out: &mut Vec<String>, s: String, cap: usize) {
    if !s.is_empty() && !out.contains(&s) && out.len() < cap {
        out.push(s);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StructuralLang {
    Rust,
    Python,
    JsTs,
    Other,
}

impl StructuralLang {
    pub fn from_ext(ext: &str) -> Self {
        match ext.trim().to_ascii_lowercase().as_str() {
            "rs" => Self::Rust,
            "py" => Self::Python,
            "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => Self::JsTs,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSymbol {
    pub line: u64,
    pub text: String,
    pub name: String,
    pub kind: &'static str,
    pub scope: Option<String>,
    pub is_public: bool,
    pub class_attr: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedFile {
    pub symbols: Vec<ParsedSymbol>,
    pub imports: Vec<String>,
    pub refs: Vec<String>,
    pub calls: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokKind {
    Ident,
    Str,
    Punct(char),
    ColonColon,
    Arrow,
    FatArrow,
    Newline,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: TokKind,
    text: String,
    line: u64,
    indent: usize,
}

fn is_ident_start(b: u8, lang: StructuralLang) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || (lang == StructuralLang::JsTs && b == b'$')
}

fn is_ident_cont(b: u8, lang: StructuralLang) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || (lang == StructuralLang::JsTs && b == b'$')
}

fn try_rust_raw_string(bytes: &[u8], start: usize) -> Option<(usize, usize, bool)> {
    // Matches r"...", r#"..."#, br"...", br#"..."#, rb"...", rb#"..."#
    // Does NOT match raw identifier `r#ident`.
    let mut i = start;
    if i + 1 < bytes.len()
        && ((bytes[i] == b'b' && bytes[i + 1] == b'r') || (bytes[i] == b'r' && bytes[i + 1] == b'b'))
    {
        i += 2;
    } else if bytes[i] == b'r' {
        i += 1;
    } else {
        return None;
    }
    let mut hashes = 0usize;
    while i < bytes.len() && bytes[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'"' {
        return None;
    }
    // content starts at i + 1
    Some((i + 1, hashes, true))
}

fn lex(source: &str, lang: StructuralLang) -> Vec<Tok> {
    let bytes = source.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0usize;
    let mut line: u64 = 1;
    let mut at_line_start = true;
    let mut line_indent = 0usize;
    // JS/TS template interpolation state: (brace_depth_when_opened)
    let mut brace_depth: usize = 0;
    let mut tpl_stack: Vec<usize> = Vec::new();

    let scan_template_chunk = |bytes: &[u8], mut idx: usize, line: &mut u64| -> (usize, bool, String) {
        let mut s = String::new();
        while idx < bytes.len() {
            let b = bytes[idx];
            if b == b'\\' && idx + 1 < bytes.len() {
                s.push(b as char);
                let nxt = bytes[idx + 1];
                if nxt == b'\n' {
                    *line += 1;
                }
                s.push(nxt as char);
                idx += 2;
                continue;
            }
            if b == b'`' {
                idx += 1;
                return (idx, false, s);
            }
            if b == b'$' && idx + 1 < bytes.len() && bytes[idx + 1] == b'{' {
                idx += 2;
                return (idx, true, s);
            }
            if b == b'\n' {
                *line += 1;
            }
            let ch = source[idx..].chars().next().unwrap();
            s.push(ch);
            idx += ch.len_utf8();
        }
        (idx, false, s)
    };

    while i < bytes.len() {
        let b = bytes[i];
        if at_line_start {
            if b == b' ' {
                line_indent += 1;
                i += 1;
                continue;
            }
            if b == b'\t' {
                line_indent += 4;
                i += 1;
                continue;
            }
            if b == b'\r' {
                i += 1;
                continue;
            }
        }
        if b == b'\r' {
            i += 1;
            continue;
        }
        if b == b'\n' {
            toks.push(Tok {
                kind: TokKind::Newline,
                text: String::new(),
                line,
                indent: line_indent,
            });
            line += 1;
            i += 1;
            at_line_start = true;
            line_indent = 0;
            continue;
        }
        if b == b' ' || b == b'\t' {
            i += 1;
            continue;
        }
        at_line_start = false;

        // Comments
        if lang == StructuralLang::Python && b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if matches!(lang, StructuralLang::Rust | StructuralLang::JsTs)
            && b == b'/'
            && i + 1 < bytes.len()
        {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                i += 2;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'\n' {
                        line += 1;
                        i += 1;
                    } else if lang == StructuralLang::Rust
                        && i + 1 < bytes.len()
                        && bytes[i] == b'/'
                        && bytes[i + 1] == b'*'
                    {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
        }

        // Rust raw strings & byte strings
        if lang == StructuralLang::Rust {
            if let Some((content_start, hashes, _)) = try_rust_raw_string(bytes, i) {
                let start_line = line;
                let mut j = content_start;
                let mut text = String::new();
                while j < bytes.len() {
                    if bytes[j] == b'"' {
                        let mut h = 0usize;
                        while h < hashes && j + 1 + h < bytes.len() && bytes[j + 1 + h] == b'#' {
                            h += 1;
                        }
                        if h == hashes {
                            j += 1 + hashes;
                            break;
                        }
                    }
                    if bytes[j] == b'\n' {
                        line += 1;
                    }
                    let ch = source[j..].chars().next().unwrap();
                    text.push(ch);
                    j += ch.len_utf8();
                }
                toks.push(Tok {
                    kind: TokKind::Str,
                    text,
                    line: start_line,
                    indent: line_indent,
                });
                i = j;
                continue;
            }
            if b == b'b' && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                i += 1; // fall through to '"' handler
            }
        }

        // Python triple-quoted and prefixed strings
        if lang == StructuralLang::Python {
            let mut prefix_len = 0usize;
            while prefix_len < 2
                && i + prefix_len < bytes.len()
                && matches!(bytes[i + prefix_len], b'r' | b'R' | b'f' | b'F' | b'b' | b'B' | b'u' | b'U')
            {
                prefix_len += 1;
            }
            if prefix_len > 0
                && i + prefix_len < bytes.len()
                && matches!(bytes[i + prefix_len], b'"' | b'\'')
            {
                let is_raw = bytes[i..i + prefix_len].iter().any(|c| *c == b'r' || *c == b'R');
                let q = bytes[i + prefix_len];
                let qstart = i + prefix_len;
                let is_triple = qstart + 2 < bytes.len() && bytes[qstart + 1] == q && bytes[qstart + 2] == q;
                let start_line = line;
                if is_triple {
                    let mut j = qstart + 3;
                    let mut text = String::new();
                    while j < bytes.len() {
                        if !is_raw && bytes[j] == b'\\' && j + 1 < bytes.len() {
                            if bytes[j + 1] == b'\n' {
                                line += 1;
                            }
                            let ch = source[j + 1..].chars().next().unwrap();
                            text.push(ch);
                            j += 1 + ch.len_utf8();
                            continue;
                        }
                        if j + 2 < bytes.len() && bytes[j] == q && bytes[j + 1] == q && bytes[j + 2] == q {
                            j += 3;
                            break;
                        }
                        if bytes[j] == b'\n' {
                            line += 1;
                        }
                        let ch = source[j..].chars().next().unwrap();
                        text.push(ch);
                        j += ch.len_utf8();
                    }
                    toks.push(Tok { kind: TokKind::Str, text, line: start_line, indent: line_indent });
                    i = j;
                    continue;
                } else {
                    let mut j = qstart + 1;
                    let mut text = String::new();
                    while j < bytes.len() {
                        if !is_raw && bytes[j] == b'\\' && j + 1 < bytes.len() {
                            let ch = source[j + 1..].chars().next().unwrap();
                            if ch == '\n' {
                                line += 1;
                            }
                            text.push(ch);
                            j += 1 + ch.len_utf8();
                            continue;
                        }
                        if bytes[j] == q {
                            j += 1;
                            break;
                        }
                        if bytes[j] == b'\n' {
                            break;
                        }
                        let ch = source[j..].chars().next().unwrap();
                        text.push(ch);
                        j += ch.len_utf8();
                    }
                    toks.push(Tok { kind: TokKind::Str, text, line: start_line, indent: line_indent });
                    i = j;
                    continue;
                }
            }
            if matches!(b, b'"' | b'\'') {
                let is_triple = i + 2 < bytes.len() && bytes[i + 1] == b && bytes[i + 2] == b;
                if is_triple {
                    let start_line = line;
                    let mut j = i + 3;
                    let mut text = String::new();
                    while j < bytes.len() {
                        if bytes[j] == b'\\' && j + 1 < bytes.len() {
                            if bytes[j + 1] == b'\n' {
                                line += 1;
                            }
                            let ch = source[j + 1..].chars().next().unwrap();
                            text.push(ch);
                            j += 1 + ch.len_utf8();
                            continue;
                        }
                        if j + 2 < bytes.len() && bytes[j] == b && bytes[j + 1] == b && bytes[j + 2] == b {
                            j += 3;
                            break;
                        }
                        if bytes[j] == b'\n' {
                            line += 1;
                        }
                        let ch = source[j..].chars().next().unwrap();
                        text.push(ch);
                        j += ch.len_utf8();
                    }
                    toks.push(Tok { kind: TokKind::Str, text, line: start_line, indent: line_indent });
                    i = j;
                    continue;
                }
            }
        }

        // JS/TS template literal
        if lang == StructuralLang::JsTs && b == b'`' {
            let start_line = line;
            let (next_i, opened_expr, text) = scan_template_chunk(bytes, i + 1, &mut line);
            toks.push(Tok { kind: TokKind::Str, text, line: start_line, indent: line_indent });
            if opened_expr {
                tpl_stack.push(brace_depth);
                brace_depth += 1;
                toks.push(Tok { kind: TokKind::Punct('{'), text: "{".into(), line, indent: line_indent });
            }
            i = next_i;
            continue;
        }

        // Normal quoted strings & Rust char vs lifetime
        if b == b'"' || (b == b'\'' && lang != StructuralLang::Rust) {
            let start_line = line;
            let quote = b;
            let mut j = i + 1;
            let mut text = String::new();
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    let ch = source[j + 1..].chars().next().unwrap();
                    if ch == '\n' {
                        line += 1;
                    }
                    text.push(ch);
                    j += 1 + ch.len_utf8();
                    continue;
                }
                if bytes[j] == quote {
                    j += 1;
                    break;
                }
                if bytes[j] == b'\n' {
                    if lang == StructuralLang::Python {
                        break;
                    }
                    line += 1;
                }
                let ch = source[j..].chars().next().unwrap();
                text.push(ch);
                j += ch.len_utf8();
            }
            toks.push(Tok { kind: TokKind::Str, text, line: start_line, indent: line_indent });
            i = j;
            continue;
        }
        if lang == StructuralLang::Rust && b == b'\'' {
            // Distinguish char literal ('a', '\n', '\'') from lifetime ('a, 'static)
            let start_line = line;
            let mut handled_char = false;
            if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                let ch = source[j..].chars().next().unwrap();
                j += ch.len_utf8();
                while j < bytes.len() && j - i <= 12 && bytes[j] != b'\n' {
                    if bytes[j] == b'\'' {
                        toks.push(Tok {
                            kind: TokKind::Str,
                            text: source[i + 1..j].to_string(),
                            line: start_line,
                            indent: line_indent,
                        });
                        i = j + 1;
                        handled_char = true;
                        break;
                    }
                    j += 1;
                }
            } else if i + 1 < bytes.len() && bytes[i + 1] != b'\n' && bytes[i + 1] != b'\'' {
                let ch = source[i + 1..].chars().next().unwrap();
                let after = i + 1 + ch.len_utf8();
                if after < bytes.len() && bytes[after] == b'\'' {
                    toks.push(Tok {
                        kind: TokKind::Str,
                        text: ch.to_string(),
                        line: start_line,
                        indent: line_indent,
                    });
                    i = after + 1;
                    handled_char = true;
                }
            }
            if handled_char {
                continue;
            }
            toks.push(Tok { kind: TokKind::Punct('\''), text: "'".into(), line, indent: line_indent });
            i += 1;
            continue;
        }

        // Rust raw identifier `r#ident`
        if lang == StructuralLang::Rust
            && b == b'r'
            && i + 2 < bytes.len()
            && bytes[i + 1] == b'#'
            && is_ident_start(bytes[i + 2], lang)
        {
            let mut j = i + 3;
            while j < bytes.len() && is_ident_cont(bytes[j], lang) {
                j += 1;
            }
            toks.push(Tok {
                kind: TokKind::Ident,
                text: source[i + 2..j].to_string(),
                line,
                indent: line_indent,
            });
            i = j;
            continue;
        }

        // Identifiers / numbers
        if is_ident_start(b, lang) {
            let mut j = i + 1;
            while j < bytes.len() && is_ident_cont(bytes[j], lang) {
                j += 1;
            }
            toks.push(Tok {
                kind: TokKind::Ident,
                text: source[i..j].to_string(),
                line,
                indent: line_indent,
            });
            i = j;
            continue;
        }
        if b.is_ascii_digit() {
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'.') {
                j += 1;
            }
            toks.push(Tok {
                kind: TokKind::Ident,
                text: source[i..j].to_string(),
                line,
                indent: line_indent,
            });
            i = j;
            continue;
        }

        // Multi-char operators
        if b == b':' && i + 1 < bytes.len() && bytes[i + 1] == b':' {
            toks.push(Tok { kind: TokKind::ColonColon, text: "::".into(), line, indent: line_indent });
            i += 2;
            continue;
        }
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            toks.push(Tok { kind: TokKind::Arrow, text: "->".into(), line, indent: line_indent });
            i += 2;
            continue;
        }
        if b == b'=' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            toks.push(Tok { kind: TokKind::FatArrow, text: "=>".into(), line, indent: line_indent });
            i += 2;
            continue;
        }

        // Braces + JS/TS template interpolation exit
        let ch = source[i..].chars().next().unwrap();
        if ch == '{' {
            brace_depth += 1;
            toks.push(Tok { kind: TokKind::Punct('{'), text: "{".into(), line, indent: line_indent });
            i += 1;
            continue;
        }
        if ch == '}' {
            brace_depth = brace_depth.saturating_sub(1);
            toks.push(Tok { kind: TokKind::Punct('}'), text: "}".into(), line, indent: line_indent });
            i += 1;
            if lang == StructuralLang::JsTs && tpl_stack.last() == Some(&brace_depth) {
                tpl_stack.pop();
                let start_line = line;
                let (next_i, opened_expr, text) = scan_template_chunk(bytes, i, &mut line);
                toks.push(Tok { kind: TokKind::Str, text, line: start_line, indent: line_indent });
                if opened_expr {
                    tpl_stack.push(brace_depth);
                    brace_depth += 1;
                    toks.push(Tok { kind: TokKind::Punct('{'), text: "{".into(), line, indent: line_indent });
                }
                i = next_i;
            }
            continue;
        }

        toks.push(Tok {
            kind: TokKind::Punct(ch),
            text: ch.to_string(),
            line,
            indent: line_indent,
        });
        i += ch.len_utf8();
    }

    toks
}

fn join_toks(toks: &[Tok]) -> String {
    let mut out = String::new();
    let mut prev_word = false;
    for t in toks {
        if t.kind == TokKind::Newline {
            continue;
        }
        let s = match t.kind {
            TokKind::Str => format!("\"{}\"", t.text),
            _ => t.text.clone(),
        };
        let is_word = matches!(t.kind, TokKind::Ident | TokKind::Str);
        let space = match t.kind {
            TokKind::Punct('(' | ')' | '[' | ']' | ',' | ';' | '.' | '<' | '>' | ':') | TokKind::ColonColon => false,
            TokKind::Arrow | TokKind::FatArrow => true,
            _ => prev_word && is_word || out.ends_with(',') || out.ends_with(':'),
        };
        if space && !out.is_empty() && !out.ends_with(' ') && !out.ends_with("::") && !out.ends_with('.') && !out.ends_with('(') {
            out.push(' ');
        }
        out.push_str(&s);
        if matches!(t.kind, TokKind::Arrow | TokKind::FatArrow) {
            out.push(' ');
        }
        prev_word = is_word || matches!(t.kind, TokKind::Punct(')' | '>' | ']'));
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect()
}

fn source_line_sig(source: &str, line_num: u64, fallback: &str) -> String {
    source
        .lines()
        .nth(line_num.saturating_sub(1) as usize)
        .map(|l| {
            let trimmed = l.trim();
            let cut = trimmed.split('{').next().unwrap_or(trimmed).trim();
            if cut.is_empty() { fallback.to_string() } else { cut.chars().take(160).collect() }
        })
        .unwrap_or_else(|| fallback.to_string())
}

fn is_rust_keyword(name: &str) -> bool {
    matches!(
        name,
        "if" | "else" | "while" | "for" | "loop" | "match" | "return" | "fn" | "struct" | "enum" | "trait"
            | "impl" | "mod" | "use" | "pub" | "let" | "mut" | "const" | "static" | "type" | "where"
            | "async" | "await" | "move" | "unsafe" | "extern" | "crate" | "super" | "self" | "Self"
            | "as" | "in" | "ref" | "break" | "continue" | "Some" | "None" | "Ok" | "Err" | "true" | "false"
    )
}

fn is_python_keyword(name: &str) -> bool {
    matches!(
        name,
        "if" | "elif" | "else" | "while" | "for" | "in" | "return" | "def" | "class" | "async" | "await"
            | "with" | "as" | "try" | "except" | "finally" | "raise" | "import" | "from" | "pass" | "break"
            | "continue" | "yield" | "lambda" | "and" | "or" | "not" | "is" | "assert" | "print" | "len"
            | "str" | "int" | "float" | "bool" | "list" | "dict" | "set" | "tuple" | "range" | "super"
            | "isinstance" | "type" | "True" | "False" | "None"
    )
}

fn is_jsts_keyword(name: &str) -> bool {
    matches!(
        name,
        "if" | "else" | "while" | "for" | "switch" | "case" | "default" | "return" | "function" | "class"
            | "interface" | "type" | "enum" | "import" | "export" | "from" | "as" | "const" | "let" | "var"
            | "async" | "await" | "try" | "catch" | "finally" | "throw" | "new" | "typeof" | "instanceof"
            | "void" | "delete" | "in" | "of" | "super" | "this" | "true" | "false" | "null" | "undefined"
            | "require"
    )
}

fn parse_rust(source: &str, toks: &[Tok]) -> ParsedFile {
    let mut out = ParsedFile::default();
    let mut brace_depth: usize = 0;
    let mut scopes: Vec<(usize, String, &'static str)> = Vec::new();
    let mut i = 0usize;

    let in_fn = |scopes: &[(usize, String, &'static str)]| scopes.iter().any(|(_, _, k)| *k == "fn");
    let current_container = |scopes: &[(usize, String, &'static str)]| -> Option<(String, &'static str)> {
        scopes
            .iter()
            .rev()
            .find(|(_, _, k)| matches!(*k, "impl" | "trait" | "mod"))
            .map(|(_, n, k)| (n.clone(), *k))
    };

    let skip_parens_or_brackets = |toks: &[Tok], mut idx: usize, open: char, close: char| -> usize {
        if idx >= toks.len() || toks[idx].kind != TokKind::Punct(open) {
            return idx;
        }
        let mut d = 1usize;
        idx += 1;
        while idx < toks.len() && d > 0 {
            if toks[idx].kind == TokKind::Punct(open) {
                d += 1;
            } else if toks[idx].kind == TokKind::Punct(close) {
                d -= 1;
            }
            idx += 1;
        }
        idx
    };

    while i < toks.len() {
        let t = &toks[i];
        if t.kind == TokKind::Newline {
            i += 1;
            continue;
        }
        if t.kind == TokKind::Punct('{') {
            brace_depth += 1;
            i += 1;
            continue;
        }
        if t.kind == TokKind::Punct('}') {
            while scopes.last().map(|(d, _, _)| *d == brace_depth).unwrap_or(false) {
                scopes.pop();
            }
            brace_depth = brace_depth.saturating_sub(1);
            i += 1;
            continue;
        }

        // Skip attributes `#[...]` / `#![...]`
        if t.kind == TokKind::Punct('#') {
            let mut j = i + 1;
            if j < toks.len() && toks[j].kind == TokKind::Punct('!') {
                j += 1;
            }
            if j < toks.len() && toks[j].kind == TokKind::Punct('[') {
                i = skip_parens_or_brackets(toks, j, '[', ']');
                continue;
            }
        }

        // Call edge extraction inside function bodies
        if in_fn(&scopes) {
            if t.kind == TokKind::Ident
                && i + 1 < toks.len()
                && toks[i + 1].kind == TokKind::Punct('(')
                && !is_rust_keyword(&t.text)
            {
                let mut callee = t.text.clone();
                if i >= 2 && toks[i - 1].kind == TokKind::ColonColon && toks[i - 2].kind == TokKind::Ident {
                    callee = format!("{}::{}", toks[i - 2].text, t.text);
                } else if i >= 2 && toks[i - 1].kind == TokKind::Punct('.') && toks[i - 2].kind == TokKind::Ident {
                    callee = format!("{}.{}", toks[i - 2].text, t.text);
                }
                push_unique_capped(&mut out.calls, callee, 80);
            }
            i += 1;
            continue;
        }

        // Module/type/impl/fn level statements (fn_depth == 0)
        let stmt_line = t.line;
        let mut j = i;
        let mut is_pub = false;
        if toks[j].kind == TokKind::Ident && toks[j].text == "pub" {
            is_pub = true;
            j += 1;
            if j < toks.len() && toks[j].kind == TokKind::Punct('(') {
                j = skip_parens_or_brackets(toks, j, '(', ')');
            }
        }
        while j < toks.len()
            && toks[j].kind == TokKind::Ident
            && matches!(toks[j].text.as_str(), "async" | "unsafe" | "const" | "default")
        {
            j += 1;
        }
        if j < toks.len() && toks[j].kind == TokKind::Ident && toks[j].text == "extern" {
            j += 1;
            if j < toks.len() && toks[j].kind == TokKind::Str {
                j += 1;
            }
        }

        if j < toks.len() && toks[j].kind == TokKind::Ident {
            let kw = toks[j].text.as_str();
            match kw {
                "use" => {
                    let mut end = j + 1;
                    while end < toks.len() && toks[end].kind != TokKind::Punct(';') {
                        end += 1;
                    }
                    let imp_str = format!("{};", join_toks(&toks[i..end]));
                    push_unique_capped(&mut out.imports, imp_str, 80);

                    // Extract module refs from `use` tree
                    let mut segs: Vec<String> = Vec::new();
                    let mut k = j + 1;
                    while k < end {
                        if toks[k].kind == TokKind::Ident {
                            let s = toks[k].text.as_str();
                            if s != "crate" && s != "super" && s != "self" && s != "as" {
                                segs.push(s.to_string());
                            }
                        } else if matches!(toks[k].kind, TokKind::Punct('{' | ',' | ';')) && !segs.is_empty() {
                            push_ref(&mut out.refs, segs.join("/"));
                            if let Some(first) = segs.first() {
                                push_ref(&mut out.refs, first.clone());
                            }
                            if toks[k].kind == TokKind::Punct(',') {
                                segs.pop();
                            } else if toks[k].kind == TokKind::Punct(';') {
                                segs.clear();
                            }
                        }
                        k += 1;
                    }
                    if !segs.is_empty() {
                        push_ref(&mut out.refs, segs.join("/"));
                        if let Some(first) = segs.first() {
                            push_ref(&mut out.refs, first.clone());
                        }
                    }
                    i = (end + 1).min(toks.len());
                    continue;
                }
                "mod" => {
                    if let Some(name_tok) = toks.get(j + 1).filter(|x| x.kind == TokKind::Ident) {
                        let mod_name = name_tok.text.clone();
                        let next = toks.get(j + 2).map(|x| &x.kind);
                        if matches!(next, Some(TokKind::Punct(';'))) {
                            let imp_str = format!("{};", join_toks(&toks[i..=j + 1]));
                            push_unique_capped(&mut out.imports, imp_str, 80);
                            push_ref(&mut out.refs, mod_name.clone());
                            let sig = source_line_sig(source, stmt_line, &join_toks(&toks[i..=j + 1]));
                            out.symbols.push(ParsedSymbol {
                                line: stmt_line,
                                text: sig,
                                name: mod_name,
                                kind: "mod",
                                scope: current_container(&scopes).map(|(n, _)| n),
                                is_public: is_pub,
                                class_attr: None,
                            });
                            i = j + 3;
                            continue;
                        } else {
                            let sig = source_line_sig(source, stmt_line, &join_toks(&toks[i..=j + 1]));
                            out.symbols.push(ParsedSymbol {
                                line: stmt_line,
                                text: sig,
                                name: mod_name.clone(),
                                kind: "mod",
                                scope: current_container(&scopes).map(|(n, _)| n),
                                is_public: is_pub,
                                class_attr: None,
                            });
                            let mut k = j + 2;
                            while k < toks.len() && !matches!(toks[k].kind, TokKind::Punct('{') | TokKind::Punct(';')) {
                                k += 1;
                            }
                            if k < toks.len() && toks[k].kind == TokKind::Punct('{') {
                                brace_depth += 1;
                                scopes.push((brace_depth, mod_name, "mod"));
                                i = k + 1;
                                continue;
                            }
                        }
                    }
                }
                "struct" | "enum" | "trait" | "type" => {
                    if let Some(name_tok) = toks.get(j + 1).filter(|x| x.kind == TokKind::Ident) {
                        let name = name_tok.text.clone();
                        let kind_str = match kw {
                            "struct" => "struct",
                            "enum" => "enum",
                            "trait" => "trait",
                            _ => "type",
                        };
                        let mut k = j + 2;
                        while k < toks.len() && !matches!(toks[k].kind, TokKind::Punct('{') | TokKind::Punct(';')) {
                            k += 1;
                        }
                        let sig = source_line_sig(source, stmt_line, &join_toks(&toks[i..k]));
                        let parent_scope = current_container(&scopes).map(|(n, _)| n);
                        out.symbols.push(ParsedSymbol {
                            line: stmt_line,
                            text: sig,
                            name: name.clone(),
                            kind: kind_str,
                            scope: parent_scope,
                            is_public: is_pub,
                            class_attr: None,
                        });
                        if k < toks.len() && toks[k].kind == TokKind::Punct('{') {
                            brace_depth += 1;
                            scopes.push((brace_depth, name, kind_str));
                            i = k + 1;
                            continue;
                        }
                        i = (k + 1).min(toks.len());
                        continue;
                    }
                }
                "impl" => {
                    let mut k = j + 1;
                    let mut last_ident = String::new();
                    let mut angle_depth = 0usize;
                    while k < toks.len() && toks[k].kind != TokKind::Punct('{') && toks[k].kind != TokKind::Punct(';') {
                        if toks[k].kind == TokKind::Ident && toks[k].text == "where" && angle_depth == 0 {
                            while k < toks.len() && toks[k].kind != TokKind::Punct('{') {
                                k += 1;
                            }
                            break;
                        }
                        if toks[k].kind == TokKind::Punct('<') {
                            angle_depth += 1;
                        } else if toks[k].kind == TokKind::Punct('>') {
                            angle_depth = angle_depth.saturating_sub(1);
                        } else if angle_depth == 0 && toks[k].kind == TokKind::Ident {
                            last_ident = toks[k].text.clone();
                        }
                        k += 1;
                    }
                    let sig = source_line_sig(source, stmt_line, &join_toks(&toks[i..k]));
                    out.symbols.push(ParsedSymbol {
                        line: stmt_line,
                        text: sig,
                        name: last_ident.clone(),
                        kind: "impl",
                        scope: current_container(&scopes).map(|(n, _)| n),
                        is_public: false,
                        class_attr: None,
                    });
                    if k < toks.len() && toks[k].kind == TokKind::Punct('{') {
                        brace_depth += 1;
                        scopes.push((brace_depth, last_ident, "impl"));
                        i = k + 1;
                        continue;
                    }
                }
                "fn" => {
                    if let Some(name_tok) = toks.get(j + 1).filter(|x| x.kind == TokKind::Ident) {
                        let name = name_tok.text.clone();
                        let mut k = j + 2;
                        while k < toks.len() && !matches!(toks[k].kind, TokKind::Punct('{') | TokKind::Punct(';')) {
                            k += 1;
                        }
                        let container = current_container(&scopes);
                        let is_method = matches!(container.as_ref().map(|(_, ck)| *ck), Some("impl" | "trait"));
                        let sig = source_line_sig(source, stmt_line, &join_toks(&toks[i..k]));
                        out.symbols.push(ParsedSymbol {
                            line: stmt_line,
                            text: sig,
                            name: name.clone(),
                            kind: if is_method { "method" } else { "fn" },
                            scope: container.map(|(n, _)| n),
                            is_public: is_pub || is_method,
                            class_attr: None,
                        });
                        if k < toks.len() && toks[k].kind == TokKind::Punct('{') {
                            brace_depth += 1;
                            scopes.push((brace_depth, name, "fn"));
                            i = k + 1;
                            continue;
                        }
                        i = (k + 1).min(toks.len());
                        continue;
                    }
                }
                _ => {}
            }
        }

        i += 1;
    }

    out
}

fn parse_python(source: &str, toks: &[Tok]) -> ParsedFile {
    let mut out = ParsedFile::default();

    // Group tokens into logical lines (honoring (), [], {} continuations)
    struct PyLine<'a> {
        line: u64,
        indent: usize,
        toks: Vec<&'a Tok>,
    }
    let mut logical: Vec<PyLine<'_>> = Vec::new();
    let mut cur: Vec<&Tok> = Vec::new();
    let mut cur_line: u64 = 1;
    let mut cur_indent: usize = 0;
    let mut paren_depth: usize = 0;
    for t in toks {
        match t.kind {
            TokKind::Newline if paren_depth == 0 => {
                if !cur.is_empty() {
                    logical.push(PyLine {
                        line: cur_line,
                        indent: cur_indent,
                        toks: std::mem::take(&mut cur),
                    });
                }
            }
            TokKind::Newline => {}
            _ => {
                if cur.is_empty() {
                    cur_line = t.line;
                    cur_indent = t.indent;
                }
                if matches!(t.kind, TokKind::Punct('(' | '[' | '{')) {
                    paren_depth += 1;
                } else if matches!(t.kind, TokKind::Punct(')' | ']' | '}')) {
                    paren_depth = paren_depth.saturating_sub(1);
                }
                cur.push(t);
            }
        }
    }
    if !cur.is_empty() {
        logical.push(PyLine {
            line: cur_line,
            indent: cur_indent,
            toks: cur,
        });
    }

    let mut scopes: Vec<(usize, String, &'static str)> = Vec::new();
    let raw_lines: Vec<&str> = source.lines().collect();

    for l in logical {
        if l.toks.is_empty() {
            continue;
        }
        // Decorator lines don't pop class/def scopes above them unless lower indent, which already matches
        while scopes.last().map(|(ind, _, _)| l.indent <= *ind).unwrap_or(false) {
            scopes.pop();
        }
        if l.toks[0].kind == TokKind::Punct('@') {
            continue;
        }

        let in_def = scopes.iter().any(|(_, _, k)| *k == "def");
        let current_class = scopes
            .iter()
            .rev()
            .find(|(_, _, k)| *k == "class")
            .map(|(_, n, _)| n.clone());

        // Scan call edges inside any function/method
        if in_def {
            for idx in 0..l.toks.len() {
                let t = l.toks[idx];
                if t.kind == TokKind::Ident
                    && idx + 1 < l.toks.len()
                    && l.toks[idx + 1].kind == TokKind::Punct('(')
                    && !is_python_keyword(&t.text)
                {
                    let callee = if idx >= 2
                        && l.toks[idx - 1].kind == TokKind::Punct('.')
                        && l.toks[idx - 2].kind == TokKind::Ident
                    {
                        format!("{}.{}", l.toks[idx - 2].text, t.text)
                    } else {
                        t.text.clone()
                    };
                    push_unique_capped(&mut out.calls, callee, 80);
                }
            }
        }

        let owned: Vec<Tok> = l.toks.iter().map(|t| (*t).clone()).collect();
        let first = l.toks[0];
        if first.kind == TokKind::Ident && first.text == "import" {
            let imp_str = join_toks(&owned);
            push_unique_capped(&mut out.imports, imp_str, 80);
            let mut k = 1usize;
            while k < l.toks.len() {
                if l.toks[k].kind == TokKind::Ident && l.toks[k].text == "as" {
                    k += 2;
                    continue;
                }
                if l.toks[k].kind == TokKind::Ident {
                    let mut path = l.toks[k].text.clone();
                    while k + 2 < l.toks.len()
                        && l.toks[k + 1].kind == TokKind::Punct('.')
                        && l.toks[k + 2].kind == TokKind::Ident
                    {
                        path.push('/');
                        path.push_str(&l.toks[k + 2].text);
                        k += 2;
                    }
                    push_ref(&mut out.refs, path);
                }
                k += 1;
            }
            continue;
        }
        if first.kind == TokKind::Ident && first.text == "from" {
            let imp_str = join_toks(&owned);
            push_unique_capped(&mut out.imports, imp_str, 80);
            let mut mod_parts = Vec::new();
            let mut k = 1usize;
            while k < l.toks.len() {
                if l.toks[k].kind == TokKind::Ident && l.toks[k].text == "import" {
                    break;
                }
                if l.toks[k].kind == TokKind::Ident {
                    mod_parts.push(l.toks[k].text.as_str());
                }
                k += 1;
            }
            if !mod_parts.is_empty() {
                push_ref(&mut out.refs, mod_parts.join("/"));
            }
            continue;
        }

        if first.kind == TokKind::Ident && first.text == "class" {
            if let Some(name_tok) = l.toks.get(1).filter(|t| t.kind == TokKind::Ident) {
                let cname = name_tok.text.clone();
                let raw_line = raw_lines
                    .get(l.line.saturating_sub(1) as usize)
                    .map(|s| s.trim().trim_end_matches(':').to_string())
                    .unwrap_or_else(|| format!("class {cname}"));
                out.symbols.push(ParsedSymbol {
                    line: l.line,
                    text: raw_line.chars().take(160).collect(),
                    name: cname.clone(),
                    kind: "class",
                    scope: current_class,
                    is_public: !cname.starts_with('_'),
                    class_attr: None,
                });
                scopes.push((l.indent, cname, "class"));
                continue;
            }
        }

        let def_pos = if first.kind == TokKind::Ident && first.text == "def" {
            Some(0usize)
        } else if first.kind == TokKind::Ident
            && first.text == "async"
            && l.toks.get(1).map(|t| t.kind == TokKind::Ident && t.text == "def").unwrap_or(false)
        {
            Some(1usize)
        } else {
            None
        };

        if let Some(dp) = def_pos {
            if let Some(name_tok) = l.toks.get(dp + 1).filter(|t| t.kind == TokKind::Ident) {
                let fname = name_tok.text.clone();
                let raw_line = raw_lines
                    .get(l.line.saturating_sub(1) as usize)
                    .map(|s| s.trim().trim_end_matches(':').to_string())
                    .unwrap_or_else(|| join_toks(&owned).trim_end_matches(':').to_string());
                let method_scope = if !in_def { current_class } else { None };
                if !in_def {
                    out.symbols.push(ParsedSymbol {
                        line: l.line,
                        text: raw_line.chars().take(160).collect(),
                        name: fname.clone(),
                        kind: if method_scope.is_some() { "method" } else { "fn" },
                        scope: method_scope,
                        is_public: !fname.starts_with('_') || fname == "__init__",
                        class_attr: None,
                    });
                }
                scopes.push((l.indent, fname, "def"));
                continue;
            }
        }

        // Class-level field annotations (`name: str`) or `self.attr = ...` inside methods (for ContractRegistry)
        if let Some(cname) = current_class {
            if !in_def
                && l.toks.len() >= 3
                && l.toks[0].kind == TokKind::Ident
                && l.toks[1].kind == TokKind::Punct(':')
            {
                let raw = raw_lines
                    .get(l.line.saturating_sub(1) as usize)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|| join_toks(&owned));
                out.symbols.push(ParsedSymbol {
                    line: l.line,
                    text: raw.chars().take(160).collect(),
                    name: l.toks[0].text.clone(),
                    kind: "field",
                    scope: Some(cname.clone()),
                    is_public: true,
                    class_attr: Some(format!("{cname}.{raw}")),
                });
            } else if in_def
                && l.toks.len() >= 4
                && l.toks[0].kind == TokKind::Ident
                && l.toks[0].text == "self"
                && l.toks[1].kind == TokKind::Punct('.')
                && l.toks[2].kind == TokKind::Ident
                && l.toks[3].kind == TokKind::Punct('=')
                && l.toks.get(4).map(|t| t.kind != TokKind::Punct('=')).unwrap_or(true)
            {
                let raw = raw_lines
                    .get(l.line.saturating_sub(1) as usize)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|| join_toks(&owned));
                out.symbols.push(ParsedSymbol {
                    line: l.line,
                    text: raw.chars().take(160).collect(),
                    name: l.toks[2].text.clone(),
                    kind: "field",
                    scope: Some(cname.clone()),
                    is_public: true,
                    class_attr: Some(format!("{cname}.{raw}")),
                });
            }
        }
    }

    out
}

fn parse_jsts(source: &str, toks: &[Tok]) -> ParsedFile {
    let mut out = ParsedFile::default();
    let mut brace_depth: usize = 0;
    let mut scopes: Vec<(usize, String, &'static str)> = Vec::new();
    let mut i = 0usize;

    let in_fn = |scopes: &[(usize, String, &'static str)]| scopes.iter().any(|(_, _, k)| *k == "fn");
    let current_class = |scopes: &[(usize, String, &'static str)]| -> Option<(usize, String)> {
        scopes
            .iter()
            .rev()
            .find(|(_, _, k)| *k == "class" || *k == "interface")
            .map(|(d, n, _)| (*d, n.clone()))
    };

    while i < toks.len() {
        let t = &toks[i];
        if t.kind == TokKind::Newline {
            i += 1;
            continue;
        }
        if t.kind == TokKind::Punct('{') {
            brace_depth += 1;
            i += 1;
            continue;
        }
        if t.kind == TokKind::Punct('}') {
            while scopes.last().map(|(d, _, _)| *d == brace_depth).unwrap_or(false) {
                scopes.pop();
            }
            brace_depth = brace_depth.saturating_sub(1);
            i += 1;
            continue;
        }

        // Call edges (anywhere inside functions or top-level code, including `require(...)` refs)
        if t.kind == TokKind::Ident
            && i + 1 < toks.len()
            && toks[i + 1].kind == TokKind::Punct('(')
        {
            if t.text == "require" {
                if let Some(arg) = toks.get(i + 2).filter(|x| x.kind == TokKind::Str) {
                    push_ref(&mut out.refs, arg.text.trim_start_matches('.').trim_start_matches('/').to_string());
                }
            } else if !is_jsts_keyword(&t.text) && in_fn(&scopes) {
                let callee = if i >= 2
                    && toks[i - 1].kind == TokKind::Punct('.')
                    && toks[i - 2].kind == TokKind::Ident
                {
                    format!("{}.{}", toks[i - 2].text, t.text)
                } else {
                    t.text.clone()
                };
                push_unique_capped(&mut out.calls, callee, 80);
            }
        }

        if in_fn(&scopes) {
            i += 1;
            continue;
        }

        let stmt_line = t.line;
        let mut j = i;
        let mut is_export = false;
        if toks[j].kind == TokKind::Ident && toks[j].text == "export" {
            is_export = true;
            j += 1;
            if j < toks.len() && toks[j].kind == TokKind::Ident && toks[j].text == "default" {
                j += 1;
            }
        }
        while j < toks.len()
            && toks[j].kind == TokKind::Ident
            && matches!(
                toks[j].text.as_str(),
                "async" | "declare" | "abstract" | "public" | "private" | "protected" | "static" | "readonly"
            )
        {
            j += 1;
        }

        if j < toks.len() && toks[j].kind == TokKind::Ident {
            let kw = toks[j].text.as_str();
            if kw == "import" || (is_export && toks[j..].iter().take_while(|x| x.kind != TokKind::Punct(';') && x.kind != TokKind::Newline).any(|x| x.kind == TokKind::Ident && x.text == "from")) {
                let mut end = j + 1;
                while end < toks.len() {
                    if toks[end].kind == TokKind::Punct(';') {
                        break;
                    }
                    if toks[end].kind == TokKind::Newline
                        && end > j + 1
                        && toks[end - 1].kind == TokKind::Str
                    {
                        break;
                    }
                    end += 1;
                }
                let imp_str = join_toks(&toks[i..end]);
                push_unique_capped(&mut out.imports, imp_str, 80);
                for k in &toks[j..end] {
                    if k.kind == TokKind::Str {
                        push_ref(&mut out.refs, k.text.trim_start_matches('.').trim_start_matches('/').to_string());
                    }
                }
                i = (end + 1).min(toks.len());
                continue;
            }

            if kw == "function" {
                let mut name_idx = j + 1;
                if name_idx < toks.len() && toks[name_idx].kind == TokKind::Punct('*') {
                    name_idx += 1;
                }
                if let Some(name_tok) = toks.get(name_idx).filter(|x| x.kind == TokKind::Ident) {
                    let fname = name_tok.text.clone();
                    let mut k = name_idx + 1;
                    while k < toks.len() && !matches!(toks[k].kind, TokKind::Punct('{') | TokKind::Punct(';')) {
                        k += 1;
                    }
                    let sig = source_line_sig(source, stmt_line, &join_toks(&toks[i..k]));
                    out.symbols.push(ParsedSymbol {
                        line: stmt_line,
                        text: sig,
                        name: fname.clone(),
                        kind: "fn",
                        scope: current_class(&scopes).map(|(_, n)| n),
                        is_public: is_export || brace_depth == 0,
                        class_attr: None,
                    });
                    if k < toks.len() && toks[k].kind == TokKind::Punct('{') {
                        brace_depth += 1;
                        scopes.push((brace_depth, fname, "fn"));
                        i = k + 1;
                        continue;
                    }
                }
            }

            if matches!(kw, "class" | "interface" | "type" | "enum") {
                if let Some(name_tok) = toks.get(j + 1).filter(|x| x.kind == TokKind::Ident) {
                    let cname = name_tok.text.clone();
                    let kind_str = match kw {
                        "class" => "class",
                        "interface" => "interface",
                        "enum" => "enum",
                        _ => "type",
                    };
                    let mut k = j + 2;
                    while k < toks.len()
                        && !matches!(toks[k].kind, TokKind::Punct('{') | TokKind::Punct(';'))
                    {
                        k += 1;
                    }
                    let sig = source_line_sig(source, stmt_line, &join_toks(&toks[i..k]));
                    out.symbols.push(ParsedSymbol {
                        line: stmt_line,
                        text: sig,
                        name: cname.clone(),
                        kind: kind_str,
                        scope: current_class(&scopes).map(|(_, n)| n),
                        is_public: is_export || brace_depth == 0,
                        class_attr: None,
                    });
                    if k < toks.len() && toks[k].kind == TokKind::Punct('{') && matches!(kw, "class" | "interface") {
                        brace_depth += 1;
                        scopes.push((brace_depth, cname, kind_str));
                        i = k + 1;
                        continue;
                    }
                }
            }

            if matches!(kw, "const" | "let" | "var") && brace_depth == 0 {
                if let Some(name_tok) = toks.get(j + 1).filter(|x| x.kind == TokKind::Ident) {
                    let cname = name_tok.text.clone();
                    let sig = source_line_sig(source, stmt_line, &join_toks(&toks[i..toks.len().min(j + 4)]));
                    out.symbols.push(ParsedSymbol {
                        line: stmt_line,
                        text: sig,
                        name: cname.clone(),
                        kind: "const",
                        scope: None,
                        is_public: is_export,
                        class_attr: None,
                    });
                    // If assigned an arrow function `const foo = (...) => { ... }`, push fn scope when '{' opens
                    let mut k = j + 2;
                    let mut saw_fat_arrow = false;
                    while k < toks.len()
                        && !matches!(toks[k].kind, TokKind::Punct('{') | TokKind::Punct(';'))
                    {
                        if toks[k].kind == TokKind::FatArrow {
                            saw_fat_arrow = true;
                        }
                        k += 1;
                    }
                    if saw_fat_arrow && k < toks.len() && toks[k].kind == TokKind::Punct('{') {
                        brace_depth += 1;
                        scopes.push((brace_depth, cname, "fn"));
                        i = k + 1;
                        continue;
                    }
                }
            }

            // Class method inside `class Foo { ... }`
            if let Some((class_depth, cname)) = current_class(&scopes) {
                if brace_depth == class_depth
                    && !is_jsts_keyword(kw)
                    && toks.get(j + 1).map(|x| x.kind == TokKind::Punct('(')).unwrap_or(false)
                {
                    let mname = kw.to_string();
                    let mut k = j + 2;
                    let mut pdepth = 1usize;
                    while k < toks.len() && pdepth > 0 {
                        if toks[k].kind == TokKind::Punct('(') {
                            pdepth += 1;
                        } else if toks[k].kind == TokKind::Punct(')') {
                            pdepth -= 1;
                        }
                        k += 1;
                    }
                    while k < toks.len() && !matches!(toks[k].kind, TokKind::Punct('{') | TokKind::Punct(';')) {
                        k += 1;
                    }
                    let sig = source_line_sig(source, stmt_line, &join_toks(&toks[i..k]));
                    out.symbols.push(ParsedSymbol {
                        line: stmt_line,
                        text: sig,
                        name: mname.clone(),
                        kind: "method",
                        scope: Some(cname),
                        is_public: !mname.starts_with('_'),
                        class_attr: None,
                    });
                    if k < toks.len() && toks[k].kind == TokKind::Punct('{') {
                        brace_depth += 1;
                        scopes.push((brace_depth, mname, "fn"));
                        i = k + 1;
                        continue;
                    }
                }
            }
        }

        i += 1;
    }

    out
}

/// Parses a source file into structural symbols, imports, module refs, and intra-repo call edges
/// using a zero-external-dependency lexer and brace/indentation-aware structural AST parsers.
pub fn parse_source(source: &str, ext: &str) -> ParsedFile {
    let lang = StructuralLang::from_ext(ext);
    match lang {
        StructuralLang::Rust => {
            let toks = lex(source, lang);
            parse_rust(source, &toks)
        }
        StructuralLang::Python => {
            let toks = lex(source, lang);
            parse_python(source, &toks)
        }
        StructuralLang::JsTs => {
            let toks = lex(source, lang);
            parse_jsts(source, &toks)
        }
        StructuralLang::Other => {
            let openers = opener_for(&ext.to_ascii_lowercase()).unwrap_or(&[]);
            let syms = symbols_of(source, openers)
                .into_iter()
                .map(|(line, text)| ParsedSymbol {
                    line,
                    text,
                    name: String::new(),
                    kind: "sym",
                    scope: None,
                    is_public: true,
                    class_attr: None,
                })
                .collect();
            ParsedFile {
                symbols: syms,
                imports: Vec::new(),
                refs: legacy_refs_of(source),
                calls: Vec::new(),
            }
        }
    }
}

/// The import/reference edges out of one file: module paths from use/mod/import/from/require lines.
fn legacy_refs_of(text: &str) -> Vec<String> {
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
        if let Some(rest) = t.strip_prefix("import ") {
            if !rest.starts_with('"') && !rest.starts_with('\'') && !rest.contains(" from ") {
                let cleaned = rest.trim_start_matches("static ").trim_end_matches(';');
                for item in cleaned.split(',') {
                    let mod_part = item.trim().trim_end_matches(".*").split_whitespace().next().unwrap_or("");
                    let norm = mod_part.trim_start_matches('.').trim_start_matches('/').replace('.', "/");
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

#[cfg(test)]
fn refs_of(text: &str) -> Vec<String> {
    let mut out = parse_source(text, "rs").refs;
    for r in parse_source(text, "py").refs {
        push_ref(&mut out, r);
    }
    for r in parse_source(text, "ts").refs {
        push_ref(&mut out, r);
    }
    out
}

#[derive(Clone, Debug, Default)]
struct FileEntry {
    mtime: u64,
    size: u64,
    symbols: Vec<(u64, String)>,
    refs: Vec<String>,
    calls: Vec<String>,
    refs_cached: bool,
}

/// Index file for `root`: workspace root keeps `index/symbols.json`; a different `cwd` (worktree/subrepo) gets its own
/// hashed index file so workspace scans never wipe out a worktree's symbols.
fn index_path_for(ctx: &Ctx, root: &Path) -> PathBuf {
    let base = real_root(ctx);
    let same = root == base
        || std::fs::canonicalize(root).ok().zip(std::fs::canonicalize(&base).ok()).is_some_and(|(a, b)| a == b);
    if same {
        ctx.root.join(INDEX_FILE)
    } else {
        let norm = crate::platform::slash_path(&std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
        let mut h: u64 = 0xcbf29ce484222325;
        for b in norm.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        ctx.root.join("index").join(format!("symbols-{:016x}.json", h))
    }
}

fn load_index_at(path: &Path) -> HashMap<String, FileEntry> {
    let mut out = HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else { return out };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return out };
    for (path, e) in v.as_object().map(|o| o.iter().collect::<Vec<_>>()).unwrap_or_default() {
        out.insert(path.clone(), FileEntry {
            mtime: e["mtime"].as_u64().unwrap_or(0),
            size: e["size"].as_u64().unwrap_or(0),
            symbols: e["symbols"].as_array().map(|a| a.iter().filter_map(|s| {
                Some((s["line"].as_u64()?, s["text"].as_str()?.to_string()))
            }).collect()).unwrap_or_default(),
            refs: e["refs"].as_array().map(|a| a.iter().filter_map(|r| r.as_str().map(String::from)).collect()).unwrap_or_default(),
            calls: e["calls"].as_array().map(|a| a.iter().filter_map(|r| r.as_str().map(String::from)).collect()).unwrap_or_default(),
            refs_cached: e.get("refs").is_some(),
        });
    }
    out
}

/// The cached index: path -> entry.
fn load_index(ctx: &Ctx) -> HashMap<String, FileEntry> {
    load_index_at(&ctx.root.join(INDEX_FILE))
}

fn save_index_at(path: &Path, index: &HashMap<String, FileEntry>) {
    let mut v = serde_json::Map::new();
    for (p, e) in index {
        v.insert(p.clone(), json!({"mtime": e.mtime, "size": e.size, "refs": e.refs, "calls": e.calls,
            "symbols": e.symbols.iter().map(|(l, t)| json!({"line": l, "text": t})).collect::<Vec<_>>()}));
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = serde_json::to_string(&Value::Object(v)).unwrap_or_default();
    let _ = crate::fslock::write_atomic(path, body.as_bytes());
}

fn skip_dir_name(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "target" | "node_modules" | "dist" | "build" | "vendor" | "__pycache__" | "worktrees" | "coverage")
}

fn mtime_size(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos().min(u64::MAX as u128) as u64;
    Some((mtime, meta.len()))
}

fn index_entry(path: &Path, mtime: u64, size: u64) -> FileEntry {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let parsed = parse_source(&text, &ext);
    let symbols = parsed
        .symbols
        .into_iter()
        .filter(|s| s.kind != "field")
        .map(|s| (s.line, s.text))
        .collect();
    FileEntry {
        mtime,
        size,
        symbols,
        refs: parsed.refs,
        calls: parsed.calls,
        refs_cached: true,
    }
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

fn refresh_index_in(ctx: &Ctx, cwd: &str) -> (usize, usize, HashMap<String, FileEntry>) {
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = root_for(ctx, cwd);
    let idx_path = index_path_for(ctx, &root);
    let mut index = load_index_at(&idx_path);
    let before_len = index.len();
    let mut changed = !idx_path.exists();
    let mut seen = HashSet::new();
    // BFS over sorted entries so shallow code trees are indexed evenly before sinking into one deep archive folder.
    let mut queue = std::collections::VecDeque::from([root.clone()]);
    while let Some(dir) = queue.pop_front() {
        if seen.len() >= MAX_FILES {
            break;
        }
        #[cfg(test)]
        VISITED_DIRS.with(|n| n.set(n.get() + 1));
        let Ok(read_entries) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = read_entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let path = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if skip_dir_name(&name) {
                continue;
            }
            // The entry itself names its type; only a link needs a look at its target.
            let is_dir = match e.file_type() {
                Ok(kind) if !kind.is_symlink() => kind.is_dir(),
                _ => path.is_dir(),
            };
            if is_dir {
                if path == ctx.root {
                    continue;
                }
                queue.push_back(path);
                continue;
            }
            if !is_source(&path) {
                continue;
            }
            let rel = crate::platform::slash_path(path.strip_prefix(&root).unwrap_or(&path));
            if seen.len() >= MAX_FILES {
                break;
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
        save_index_at(&idx_path, &index);
    }
    (files, symbols, index)
}

pub fn refresh_in(ctx: &Ctx, cwd: &str) -> (usize, usize) {
    let (files, symbols, _) = refresh_index_in(ctx, cwd);
    (files, symbols)
}

/// Brings the index up to date before a turn uses it and waits for it at most `wait`. A larger project finishes in the
/// background, and the turn takes the index of the last walk.
pub fn refresh_soon(ctx: &Ctx, wait: Duration) {
    static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if BUSY.swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
    let own = ctx.clone();
    let (done, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| refresh(&own)));
        BUSY.store(false, std::sync::atomic::Ordering::SeqCst);
        let _ = done.send(());
    });
    let _ = ready.recv_timeout(wait);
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
            if skip_dir_name(&name) {
                return false;
            }
        }
    }
    let rel = crate::platform::slash_path(&rel_path);
    let idx_path = index_path_for(ctx, &root);
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut index = load_index_at(&idx_path);
    let Some((mtime, size)) = mtime_size(file_path) else {
        if index.remove(&rel).is_some() {
            save_index_at(&idx_path, &index);
            return true;
        }
        return false;
    };
    index.insert(rel, index_entry(file_path, mtime, size));
    save_index_at(&idx_path, &index);
    true
}

/// The pause before the next background walk: the interval, or 20 times the last walk when that is longer. A project
/// whose walk takes seconds then costs at most 5 % of the time.
pub fn pause_after(took: Duration, interval: Duration) -> Duration {
    interval.max(took.saturating_mul(20))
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
            let begun = Instant::now();
            let _ = refresh_in(&ctx, &cwd);
            let step = Duration::from_millis(200);
            let mut last = Instant::now();
            let mut pause = pause_after(last - begun, interval);
            while !stop_bg.load(Ordering::SeqCst) {
                std::thread::sleep(step.min(interval));
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                if last.elapsed() >= pause {
                    let begun = Instant::now();
                    let _ = refresh_in(&ctx, &cwd);
                    last = Instant::now();
                    pause = pause_after(last - begun, interval);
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
    let paths: Vec<(&String, &FileEntry)> = index.iter().collect();
    let mut by_cpath: HashMap<String, usize> = HashMap::with_capacity(paths.len());
    let mut by_stem: HashMap<String, Vec<usize>> = HashMap::with_capacity(paths.len());
    let mut path_idx: HashMap<&str, usize> = HashMap::with_capacity(paths.len());

    for (i, (cand, _)) in paths.iter().enumerate() {
        path_idx.insert(cand.as_str(), i);
        let cpath = cand.replace('\\', "/");
        let file = cpath.rsplit('/').next().unwrap_or(&cpath);
        let stem = file.split('.').next().unwrap_or(file).to_string();
        by_stem.entry(stem).or_default().push(i);
        by_cpath.entry(cpath).or_insert(i);
    }

    let mut hit_counts = vec![0usize; paths.len()];
    let mut matched: HashSet<usize> = HashSet::new();
    for (src_path, entry) in &paths {
        let Some(&src_i) = path_idx.get(src_path.as_str()) else { continue };
        for r in &entry.refs {
            let norm = r.replace("::", "/");
            matched.clear();
            if let Some(&i) = by_cpath.get(norm.as_str()) {
                if i != src_i {
                    matched.insert(i);
                }
            }
            for (slash_at, _) in norm.match_indices('/') {
                let tail = &norm[slash_at + 1..];
                if let Some(&i) = by_cpath.get(tail) {
                    if i != src_i {
                        matched.insert(i);
                    }
                }
            }
            for seg in norm.split('/').filter(|s| !s.is_empty()) {
                if let Some(cands) = by_stem.get(seg) {
                    for &i in cands {
                        if i != src_i {
                            matched.insert(i);
                        }
                    }
                }
            }
            for &i in &matched {
                hit_counts[i] += 1;
            }
        }
    }
    let mut rows: Vec<(String, usize, usize)> = paths
        .into_iter()
        .enumerate()
        .map(|(i, (p, e))| (p.clone(), hit_counts[i], e.symbols.len()))
        .collect();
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
    let (files, symbols, index) = refresh_index_in(ctx, cwd);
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
    let (_, _, index) = refresh_index_in(ctx, cwd);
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
    hits.sort_by(|a, b| {
        let def_score = |sig: &str| -> u8 {
            let pat_fn = format!("fn {needle}");
            let pat_def = format!("def {needle}");
            let pat_struct = format!("struct {needle}");
            let pat_enum = format!("enum {needle}");
            let pat_class = format!("class {needle}");
            let pat_type = format!("type {needle}");
            if sig.contains(&pat_fn)
                || sig.contains(&pat_def)
                || sig.contains(&pat_struct)
                || sig.contains(&pat_enum)
                || sig.contains(&pat_class)
                || sig.contains(&pat_type)
            {
                0
            } else {
                1
            }
        };
        def_score(&a.2)
            .cmp(&def_score(&b.2))
            .then(a.0.cmp(&b.0))
            .then(a.1.cmp(&b.1))
    });
    if hits.is_empty() {
        return format!("no symbol matching '{}' in code graph ({} indexed files).", needle, index.len());
    }
    let shown: Vec<_> = hits.iter().take(15).cloned().collect();
    let mut out = format!("graph_locate '{}': {} match{} ({} indexed files)\n", needle, hits.len(), if hits.len() == 1 { "" } else { "es" }, index.len());
    for (path, line, text) in &shown {
        out.push_str(&format!("{}:{}  {}\n", path, line, text.chars().take(110).collect::<String>()));
        let refs = find_inbound_refs(&index, path, 5);
        if !refs.is_empty() {
            out.push_str(&format!("  1-hop refs: {}\n", refs.join(", ")));
        }
    }
    out
}

fn find_inbound_refs(index: &HashMap<String, FileEntry>, target_path: &str, limit: usize) -> Vec<String> {
    let cpath = target_path.replace('\\', "/");
    let stem = cpath.rsplit('/').next().unwrap_or(&cpath).split('.').next().unwrap_or(&cpath);
    let mut refs: Vec<String> = index
        .iter()
        .filter(|(other, _)| *other != target_path)
        .filter(|(_, other_entry)| {
            other_entry.refs.iter().any(|r| {
                let norm = r.replace("::", "/");
                norm == cpath || norm.ends_with(&format!("/{}", cpath)) || norm.split('/').any(|seg| seg == stem)
            })
        })
        .map(|(other, _)| other.clone())
        .collect();
    refs.sort();
    refs.truncate(limit);
    refs
}

fn push_capped(buf: &mut String, piece: &str, max_chars: usize) -> bool {
    if buf.chars().count() + piece.chars().count() <= max_chars {
        buf.push_str(piece);
        true
    } else {
        let rem = max_chars.saturating_sub(buf.chars().count());
        if rem > 16 {
            buf.extend(piece.chars().take(rem.saturating_sub(1)));
            buf.push('…');
        }
        false
    }
}

/// Resolves matching symbols from the Project Graph into bounded `(path, start_line, limit_lines, sig, inbound_refs)` tuples.
pub fn resolve_symbol_slices(
    ctx: &Ctx,
    symbol: &str,
    cwd: &str,
    radius_lines: usize,
) -> Vec<(String, usize, usize, String, Vec<String>)> {
    let needle = symbol.trim();
    if needle.is_empty() {
        return Vec::new();
    }
    let (_, _, index) = refresh_index_in(ctx, cwd);
    if index.is_empty() {
        return Vec::new();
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
    hits.sort_by(|a, b| {
        let def_score = |sig: &str| -> u8 {
            let pat_fn = format!("fn {needle}");
            let pat_def = format!("def {needle}");
            let pat_struct = format!("struct {needle}");
            let pat_enum = format!("enum {needle}");
            let pat_class = format!("class {needle}");
            let pat_type = format!("type {needle}");
            if sig.contains(&pat_fn)
                || sig.contains(&pat_def)
                || sig.contains(&pat_struct)
                || sig.contains(&pat_enum)
                || sig.contains(&pat_class)
                || sig.contains(&pat_type)
            {
                0
            } else {
                1
            }
        };
        def_score(&a.2)
            .cmp(&def_score(&b.2))
            .then(a.0.cmp(&b.0))
            .then(a.1.cmp(&b.1))
    });
    let limit_lines = radius_lines.clamp(10, 120);
    hits.into_iter()
        .take(5)
        .map(|(path, line, text)| {
            let start_line = (line as usize).saturating_sub(2).max(1);
            let refs = find_inbound_refs(&index, &path, 5);
            (path, start_line, limit_lines, text, refs)
        })
        .collect()
}

/// Returns a bounded 1-hop Project Graph subgraph summary (~1,400 chars max) for a target file.
pub fn subgraph_for_file(ctx: &Ctx, file_path: &str, cwd: &str, max_neighbors: usize) -> String {
    let mut norm = file_path.trim().replace('\\', "/");
    while let Some(stripped) = norm.strip_prefix("./") {
        norm = stripped.to_string();
    }
    if norm.is_empty() {
        return String::new();
    }
    let (_, _, index) = refresh_index_in(ctx, cwd);
    if index.is_empty() {
        return String::new();
    }
    let matched_key = if index.contains_key(&norm) {
        Some(norm.clone())
    } else {
        let suffix = format!("/{}", norm);
        let mut cands: Vec<&String> = index
            .keys()
            .filter(|k| {
                let kc = k.replace('\\', "/");
                kc == norm || kc.ends_with(&suffix)
            })
            .collect();
        cands.sort_by_key(|k| k.len());
        cands.first().map(|k| (*k).clone())
    };
    let Some(key) = matched_key else {
        return String::new();
    };
    let Some(entry) = index.get(&key) else {
        return String::new();
    };
    let cap = 1_400usize;
    let limit_n = max_neighbors.max(1);
    let mut out = format!("1-hop Project Graph for {}:\n", key);
    if !entry.symbols.is_empty() {
        if !push_capped(&mut out, "  Symbols:\n", cap) {
            return out;
        }
        for (line, sig) in entry.symbols.iter().take(12) {
            let piece = format!("    :{} {}\n", line, sig.chars().take(90).collect::<String>());
            if !push_capped(&mut out, &piece, cap) {
                return out;
            }
        }
    }
    let mut outbound: Vec<String> = Vec::new();
    for r in &entry.refs {
        let r_norm = r.replace("::", "/");
        for cand in index.keys() {
            if cand == &key || outbound.contains(cand) {
                continue;
            }
            let cpath = cand.replace('\\', "/");
            let stem = cpath.rsplit('/').next().unwrap_or(&cpath).split('.').next().unwrap_or(&cpath);
            if r_norm == cpath || r_norm.ends_with(&format!("/{}", cpath)) || r_norm.split('/').any(|s| s == stem) {
                outbound.push(cand.clone());
            }
        }
    }
    outbound.sort();
    outbound.truncate(limit_n);
    if !outbound.is_empty() {
        if !push_capped(&mut out, "  Outbound imports:\n", cap) {
            return out;
        }
        for dep in &outbound {
            if !push_capped(&mut out, &format!("    {}\n", dep), cap) {
                return out;
            }
            if let Some(dep_entry) = index.get(dep) {
                for (line, sig) in dep_entry.symbols.iter().take(5) {
                    if !push_capped(&mut out, &format!("      :{} {}\n", line, sig.chars().take(80).collect::<String>()), cap) {
                        return out;
                    }
                }
            }
        }
    }
    let inbound = find_inbound_refs(&index, &key, limit_n);
    if !inbound.is_empty() {
        let _ = push_capped(&mut out, &format!("  Inbound refs: {}\n", inbound.join(", ")), cap);
    }
    out
}

/// Personalized PageRank damping factor and global PageRank floor mix weight.
pub const PPR_ALPHA: f64 = 0.85;
pub const PPR_GLOBAL_FLOOR: f64 = 0.20;
const FILE_GRAPH_CACHE_CAP: usize = 8;

type FileGraphCacheKey = (PathBuf, u128, u64);

struct FileGraphCacheEntry {
    key: FileGraphCacheKey,
    graph: Arc<FileGraph>,
}

fn file_graph_cache() -> &'static Mutex<Vec<FileGraphCacheEntry>> {
    static CACHE: std::sync::OnceLock<Mutex<Vec<FileGraphCacheEntry>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::with_capacity(FILE_GRAPH_CACHE_CAP)))
}

/// Clears the process-wide `FileGraph` LRU cache.
pub fn clear_file_graph_cache() {
    if let Ok(mut guard) = file_graph_cache().lock() {
        guard.clear();
    }
}

fn index_cache_key(ctx: &Ctx) -> Option<FileGraphCacheKey> {
    let index_path = ctx.root.join(INDEX_FILE);
    let meta = std::fs::metadata(&index_path).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let canon_root = std::fs::canonicalize(&ctx.root).unwrap_or_else(|_| ctx.root.clone());
    Some((canon_root, mtime_nanos, meta.len()))
}

/// Directed dependency and symbol-call graph over indexed repository files.
#[derive(Debug, Clone, Default)]
pub struct FileGraph {
    pub nodes: Vec<String>,
    pub edges: Vec<Vec<(usize, f64)>>,
    pub symbol_counts: Vec<usize>,
    pub symbols: Vec<Vec<(u64, String)>>,
    pub path_to_idx: HashMap<String, usize>,
}

fn ppr_query_tokens(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in query.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-' && c != '/' && c != '.') {
        let t = raw.trim_matches(|c: char| c == '.' || c == '/').to_ascii_lowercase();
        if t.len() < 2 {
            continue;
        }
        if matches!(
            t.as_str(),
            "the" | "and" | "for" | "with" | "from" | "this" | "that" | "into" | "file" | "code" | "fix" | "add" | "update"
        ) {
            continue;
        }
        if seen.insert(t.clone()) {
            out.push(t.clone());
        }
        for sub in t.split(['/', '.']) {
            if sub.len() >= 2 && seen.insert(sub.to_string()) {
                out.push(sub.to_string());
            }
        }
    }
    out
}

impl FileGraph {
    /// Builds a `FileGraph` by refreshing the repomap index for `cwd`.
    pub fn build(ctx: &Ctx, cwd: &str) -> Self {
        let (_, _, index) = refresh_index_in(ctx, cwd);
        Self::from_index(&index)
    }

    /// Loads a `FileGraph` from the cached repomap index without walking the filesystem,
    /// reusing an 8-entry thread-safe LRU cache keyed by `(canonical_root, index_mtime_nanos, index_len)`.
    pub fn from_saved_index_cached(ctx: &Ctx) -> Option<Arc<Self>> {
        let key = index_cache_key(ctx)?;
        if let Ok(mut guard) = file_graph_cache().lock() {
            if let Some(pos) = guard.iter().position(|e| e.key == key) {
                let entry = guard.remove(pos);
                let graph = Arc::clone(&entry.graph);
                guard.push(entry);
                return Some(graph);
            }
        }
        let index = load_index(ctx);
        if index.is_empty() {
            return None;
        }
        let graph = Arc::new(Self::from_index(&index));
        if let Ok(mut guard) = file_graph_cache().lock() {
            // Drop any stale entry for the same canonical root before inserting the fresh one.
            guard.retain(|e| e.key.0 != key.0);
            if guard.len() >= FILE_GRAPH_CACHE_CAP {
                guard.remove(0);
            }
            guard.push(FileGraphCacheEntry {
                key,
                graph: Arc::clone(&graph),
            });
        }
        Some(graph)
    }

    /// Loads a `FileGraph` from the cached repomap index without walking the filesystem.
    pub fn from_saved_index(ctx: &Ctx) -> Option<Self> {
        Self::from_saved_index_cached(ctx).map(|g| (*g).clone())
    }

    fn from_index(index: &HashMap<String, FileEntry>) -> Self {
        if index.is_empty() {
            return Self::default();
        }
        let mut keys: Vec<String> = index.keys().cloned().collect();
        keys.sort();

        let n = keys.len();
        let mut path_to_idx = HashMap::with_capacity(n);
        let mut symbol_counts = Vec::with_capacity(n);
        let mut symbols = Vec::with_capacity(n);
        let mut by_cpath: HashMap<String, usize> = HashMap::with_capacity(n);
        let mut by_stem: HashMap<String, Vec<usize>> = HashMap::with_capacity(n);
        let mut by_symbol_name: HashMap<String, Vec<usize>> = HashMap::with_capacity(n * 2);

        for (i, path) in keys.iter().enumerate() {
            path_to_idx.insert(path.clone(), i);
            let entry = &index[path];
            symbol_counts.push(entry.symbols.len());
            symbols.push(entry.symbols.clone());

            let cpath = path.replace('\\', "/");
            let file = cpath.rsplit('/').next().unwrap_or(&cpath);
            let stem = file.split('.').next().unwrap_or(file).to_string();
            by_stem.entry(stem).or_default().push(i);
            by_cpath.entry(cpath).or_insert(i);

            for (_, sig) in &entry.symbols {
                for ident in sig.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                    if ident.len() >= 3
                        && !is_rust_keyword(ident)
                        && !is_python_keyword(ident)
                        && !is_jsts_keyword(ident)
                    {
                        by_symbol_name.entry(ident.to_string()).or_default().push(i);
                    }
                }
            }
        }

        let mut edge_weights: Vec<HashMap<usize, f64>> = vec![HashMap::new(); n];
        for (src_i, path) in keys.iter().enumerate() {
            let entry = &index[path];
            for r in &entry.refs {
                let norm = r.replace("::", "/");
                let mut targets = HashSet::new();
                if let Some(&dst) = by_cpath.get(norm.as_str()) {
                    if dst != src_i {
                        targets.insert(dst);
                    }
                }
                for (slash_at, _) in norm.match_indices('/') {
                    if let Some(&dst) = by_cpath.get(&norm[slash_at + 1..]) {
                        if dst != src_i {
                            targets.insert(dst);
                        }
                    }
                }
                for seg in norm.split('/').filter(|s| !s.is_empty()) {
                    if let Some(cands) = by_stem.get(seg) {
                        for &dst in cands {
                            if dst != src_i {
                                targets.insert(dst);
                            }
                        }
                    }
                }
                for dst in targets {
                    *edge_weights[src_i].entry(dst).or_insert(0.0) += 1.0;
                    *edge_weights[dst].entry(src_i).or_insert(0.0) += 0.2;
                }
            }
            for call in &entry.calls {
                let tail = call.rsplit('.').next().unwrap_or(call);
                if let Some(cands) = by_symbol_name.get(tail) {
                    if cands.len() <= 4 {
                        for &dst in cands {
                            if dst != src_i {
                                *edge_weights[src_i].entry(dst).or_insert(0.0) += 0.5;
                                *edge_weights[dst].entry(src_i).or_insert(0.0) += 0.1;
                            }
                        }
                    }
                }
            }
        }

        let edges = edge_weights
            .into_iter()
            .map(|m| {
                let mut v: Vec<(usize, f64)> = m.into_iter().collect();
                v.sort_by_key(|&(dst, _)| dst);
                v
            })
            .collect();

        Self {
            nodes: keys,
            edges,
            symbol_counts,
            symbols,
            path_to_idx,
        }
    }

    /// Computes normalized seed teleportation distribution for `query`.
    pub fn seed_scores_for_query(&self, query: &str) -> (Vec<f64>, bool) {
        let n = self.nodes.len();
        if n == 0 {
            return (Vec::new(), false);
        }
        let tokens = ppr_query_tokens(query);
        if tokens.is_empty() {
            return (vec![1.0 / n as f64; n], false);
        }
        let mut raw = vec![0.0f64; n];
        for (i, path) in self.nodes.iter().enumerate() {
            let low_path = path.replace('\\', "/").to_ascii_lowercase();
            let file = low_path.rsplit('/').next().unwrap_or(&low_path);
            let stem = file.split('.').next().unwrap_or(file);
            for tok in &tokens {
                if stem == tok || file == tok {
                    raw[i] += 4.0;
                } else if low_path.contains(tok.as_str()) {
                    raw[i] += 2.5;
                }
                for (_, sig) in &self.symbols[i] {
                    if sig.to_ascii_lowercase().contains(tok.as_str()) {
                        raw[i] += 2.0;
                        break;
                    }
                }
            }
        }
        let sum: f64 = raw.iter().sum();
        if sum <= 0.0 {
            (vec![1.0 / n as f64; n], false)
        } else {
            for v in &mut raw {
                *v /= sum;
            }
            (raw, true)
        }
    }

    fn run_pagerank(&self, seed: &[f64], alpha: f64, iterations: usize) -> Vec<f64> {
        let n = self.nodes.len();
        if n == 0 {
            return Vec::new();
        }
        let mut norm_seed = seed.to_vec();
        let seed_sum: f64 = norm_seed.iter().sum();
        if seed_sum <= 0.0 {
            norm_seed.fill(1.0 / n as f64);
        } else {
            for v in &mut norm_seed {
                *v /= seed_sum;
            }
        }

        let out_sums: Vec<f64> = self
            .edges
            .iter()
            .map(|adj| adj.iter().map(|&(_, w)| w).sum::<f64>())
            .collect();

        let mut rank = norm_seed.clone();
        for _ in 0..iterations.max(1) {
            let mut next = vec![0.0f64; n];
            let mut dangling = 0.0f64;
            for (u, adj) in self.edges.iter().enumerate() {
                let wsum = out_sums[u];
                if wsum <= 0.0 {
                    dangling += rank[u];
                } else {
                    for &(v, w) in adj {
                        next[v] += alpha * rank[u] * (w / wsum);
                    }
                }
            }
            for i in 0..n {
                next[i] += (1.0 - alpha + alpha * dangling) * norm_seed[i];
            }
            let total: f64 = next.iter().sum();
            if total > 0.0 {
                for v in &mut next {
                    *v /= total;
                }
            }
            rank = next;
        }
        rank
    }

    /// Computes global PageRank scores with damping `alpha`.
    pub fn global_pagerank(&self, alpha: f64, iterations: usize) -> Vec<f64> {
        let n = self.nodes.len();
        if n == 0 {
            return Vec::new();
        }
        let uniform = vec![1.0 / n as f64; n];
        self.run_pagerank(&uniform, alpha, iterations)
    }

    /// Computes Personalized PageRank (`alpha = 0.85`) blended with a 20% global PageRank floor
    /// from a precomputed seed distribution.
    pub(crate) fn personalized_pagerank_from_seed(&self, seed: &[f64], has_match: bool) -> Vec<(String, f64)> {
        if self.nodes.is_empty() {
            return Vec::new();
        }
        let global = self.global_pagerank(PPR_ALPHA, 25);
        let ppr = if has_match {
            self.run_pagerank(seed, PPR_ALPHA, 25)
        } else {
            global.clone()
        };
        let mut out: Vec<(usize, f64)> = (0..self.nodes.len())
            .map(|i| {
                let blended = (1.0 - PPR_GLOBAL_FLOOR) * ppr[i] + PPR_GLOBAL_FLOOR * global[i];
                let floored = blended.max(PPR_GLOBAL_FLOOR * global[i]);
                (i, floored)
            })
            .collect();
        out.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then(self.symbol_counts[b.0].cmp(&self.symbol_counts[a.0]))
                .then(self.nodes[a.0].cmp(&self.nodes[b.0]))
        });
        out.into_iter()
            .map(|(i, s)| (self.nodes[i].clone(), s))
            .collect()
    }

    /// Computes query-seeded Personalized PageRank (`alpha = 0.85`) blended with a 20% global PageRank floor.
    pub fn personalized_pagerank(&self, query: &str) -> Vec<(String, f64)> {
        if self.nodes.is_empty() {
            return Vec::new();
        }
        let (seed, has_match) = self.seed_scores_for_query(query);
        self.personalized_pagerank_from_seed(&seed, has_match)
    }

    /// Returns concise node metadata (symbols and graph neighbor features) for context packing.
    pub fn top_symbols(&self, path: &str, max: usize) -> Vec<(u64, String)> {
        let Some(&idx) = self.path_to_idx.get(path) else {
            return Vec::new();
        };
        self.symbols[idx].iter().take(max).cloned().collect()
    }

    /// Returns normalized graph/symbol overlap features for submodular redundancy modeling.
    pub fn overlap_features(&self, path: &str) -> Vec<(String, f64)> {
        let Some(&idx) = self.path_to_idx.get(path) else {
            return Vec::new();
        };
        let mut feats = Vec::new();
        feats.push((format!("node:{}", path), 0.65));
        if let Some(dir) = path.rsplit_once('/').map(|(d, _)| d) {
            feats.push((format!("dir:{dir}"), 0.15));
        }
        for &(nbr, w) in self.edges[idx].iter().take(6) {
            let weight = (0.20 * w.min(1.0)).max(0.05);
            feats.push((format!("edge:{}", self.nodes[nbr]), weight));
        }
        feats
    }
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
    fn the_walk_ends_at_the_file_limit() {
        let dir = std::env::temp_dir().join(format!("penelope-repomap-limit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Two folders, each with enough files to fill the index alone.
        for d in 0..2 {
            let sub = dir.join(format!("d{d}"));
            std::fs::create_dir_all(&sub).unwrap();
            for f in 0..MAX_FILES {
                std::fs::write(sub.join(format!("f{f}.txt")), "").unwrap();
            }
        }
        let ctx = crate::config::load(&dir.join(".penelope"));
        VISITED_DIRS.with(|n| n.set(0));
        let (files, _) = refresh_in(&ctx, &dir.to_string_lossy());
        let visited = VISITED_DIRS.with(|n| n.get());
        assert_eq!(files, MAX_FILES);
        assert_eq!(visited, 2, "the root and one full folder; the other one cannot add a file");
        // The second walk keeps the same files, so the index file is not written again.
        let index = ctx.root.join(INDEX_FILE);
        let before = std::fs::metadata(&index).unwrap().modified().unwrap();
        assert_eq!(refresh_in(&ctx, &dir.to_string_lossy()).0, MAX_FILES);
        assert_eq!(std::fs::metadata(&index).unwrap().modified().unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_slow_walk_gets_a_longer_pause() {
        let interval = Duration::from_secs(30);
        assert_eq!(pause_after(Duration::from_millis(40), interval), interval);
        assert_eq!(pause_after(Duration::from_secs(12), interval), Duration::from_secs(240));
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

    #[test]
    fn subgraph_and_symbol_slices_return_bounded_one_hop_context() {
        let dir = std::env::temp_dir().join(format!("penelope-repomap-sub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/store.rs"),
            "pub struct Store {}\npub fn save_item(x: i32) -> i32 { x + 1 }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/service.rs"),
            "use crate::store::save_item;\npub fn run_service() -> i32 { save_item(2) }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/handler.rs"),
            "use crate::service::run_service;\npub fn handle_call() -> i32 {\n    run_service()\n}\n",
        )
        .unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let slices = resolve_symbol_slices(&ctx, "run_service", "", 30);
        assert_eq!(slices.len(), 1, "{:?}", slices);
        assert_eq!(slices[0].0, "src/service.rs");
        assert!(slices[0].4.contains(&"src/handler.rs".to_string()), "{:?}", slices[0].4);

        let sub = subgraph_for_file(&ctx, "src/service.rs", "", 4);
        assert!(sub.chars().count() <= 1_400, "len={}", sub.chars().count());
        assert!(sub.contains("1-hop Project Graph for src/service.rs"), "{}", sub);
        assert!(sub.contains("run_service"), "{}", sub);
        assert!(sub.contains("src/store.rs"), "{}", sub);
        assert!(sub.contains("save_item"), "{}", sub);
        assert!(sub.contains("Inbound refs: src/handler.rs"), "{}", sub);
        assert!(subgraph_for_file(&ctx, "src/missing.rs", "", 4).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn structural_parser_skips_comments_raw_triple_template_strings_and_tracks_scopes_and_calls() {
        // Rust: nested block comments, raw strings r#"..."#, lifetimes 'a, nested mod/impl scopes, multiline use, call edges
        let rs_src = r####"
// fn fake_in_line_comment() {}
/* outer /* nested block comment: fn fake_nested() {} use fake::mod; */ fn still_commented() {} */
use crate::db::{
    connect,
    Pool,
};

pub struct Service<'a> {
    name: &'a str,
}

impl<'a> Service<'a> {
    pub fn process(&self) -> &'a str {
        let raw = r#"
            fn fake_inside_raw_string() {}
            use fake::raw_import;
            fake_raw_call();
        "#;
        let ch = '\'';
        let _ = (raw, ch);
        let conn = connect();
        helper_fn(conn)
    }
}

pub mod nested {
    pub enum Mode { Fast, Safe }
    pub fn inner_fn() {
        Mode::Fast;
        compute_value();
    }
}
"####;
        let rs = parse_source(rs_src, "rs");
        let rs_names: Vec<&str> = rs.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(rs_names.contains(&"Service"), "{rs_names:?}");
        assert!(rs_names.contains(&"process"), "{rs_names:?}");
        assert!(rs_names.contains(&"nested"), "{rs_names:?}");
        assert!(rs_names.contains(&"Mode"), "{rs_names:?}");
        assert!(rs_names.contains(&"inner_fn"), "{rs_names:?}");
        assert!(!rs_names.iter().any(|n| n.contains("fake")), "comment/raw string leaked: {rs_names:?}");
        let proc_sym = rs.symbols.iter().find(|s| s.name == "process").unwrap();
        assert_eq!(proc_sym.kind, "method");
        assert_eq!(proc_sym.scope.as_deref(), Some("Service"));
        assert!(rs.refs.contains(&"db/connect".to_string()) && rs.refs.contains(&"db/Pool".to_string()), "{:?}", rs.refs);
        assert!(!rs.refs.iter().any(|r| r.contains("fake")), "{:?}", rs.refs);
        assert!(rs.calls.contains(&"connect".to_string()) && rs.calls.contains(&"helper_fn".to_string()) && rs.calls.contains(&"compute_value".to_string()), "{:?}", rs.calls);
        assert!(!rs.calls.contains(&"fake_raw_call".to_string()), "{:?}", rs.calls);

        // Python: # comments, triple-quoted strings, multiline imports, class/method indentation scopes, call edges
        let py_src = r#"
"""
def fake_in_docstring():
    fake_doc_call()
"""
# class FakeComment:
from services.auth import (
    verify_token,
    hash_pw,
)

class AuthController:
    role: str

    def __init__(self, secret: str) -> None:
        self.secret = secret

    async def handle(self, tok: str) -> bool:
        doc = '''
        def fake_nested_triple():
            pass
        '''
        return verify_token(tok, self.secret)
"#;
        let py = parse_source(py_src, "py");
        let py_names: Vec<&str> = py.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(py_names.contains(&"AuthController"), "{py_names:?}");
        assert!(py_names.contains(&"handle"), "{py_names:?}");
        assert!(!py_names.iter().any(|n| n.contains("fake") || n.contains("Fake")), "{py_names:?}");
        let handle_sym = py.symbols.iter().find(|s| s.name == "handle").unwrap();
        assert_eq!(handle_sym.kind, "method");
        assert_eq!(handle_sym.scope.as_deref(), Some("AuthController"));
        assert!(py.refs.contains(&"services/auth".to_string()), "{:?}", py.refs);
        assert!(py.calls.contains(&"verify_token".to_string()), "{:?}", py.calls);
        assert!(!py.calls.contains(&"fake_doc_call".to_string()), "{:?}", py.calls);

        // JS/TS: line/block comments, template literals with ${...} interpolation, escaped quotes, nested class methods, imports, calls
        let ts_src = r#"
// export function fakeLineComment() {}
/*
export class FakeBlockComment {}
*/
import {
    loadConfig,
    saveConfig,
} from "./core/config";

export interface UserRecord {
    id: string;
}

export class ApiHandler {
    async dispatch(id: string): Promise<string> {
        const msg = `function fakeInTemplate() {} \"escaped\" ${formatId(id)} end`;
        const cfg = loadConfig(id);
        return this.render(cfg, msg);
    }

    private render(cfg: unknown, msg: string): string {
        return msg;
    }
}
"#;
        let ts = parse_source(ts_src, "ts");
        let ts_names: Vec<&str> = ts.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(ts_names.contains(&"UserRecord"), "{ts_names:?}");
        assert!(ts_names.contains(&"ApiHandler"), "{ts_names:?}");
        assert!(ts_names.contains(&"dispatch"), "{ts_names:?}");
        assert!(ts_names.contains(&"render"), "{ts_names:?}");
        assert!(!ts_names.iter().any(|n| n.contains("fake") || n.contains("Fake")), "{ts_names:?}");
        let disp = ts.symbols.iter().find(|s| s.name == "dispatch").unwrap();
        assert_eq!(disp.kind, "method");
        assert_eq!(disp.scope.as_deref(), Some("ApiHandler"));
        assert!(ts.refs.contains(&"core/config".to_string()), "{:?}", ts.refs);
        assert!(ts.calls.contains(&"formatId".to_string()), "template interpolation call must be extracted: {:?}", ts.calls);
        assert!(ts.calls.contains(&"loadConfig".to_string()) && ts.calls.contains(&"this.render".to_string()), "{:?}", ts.calls);
    }

    #[test]
    fn file_graph_personalized_pagerank_boosts_seeded_neighbors_and_keeps_global_floor() {
        let dir = std::env::temp_dir().join(format!("penelope-repomap-ppr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/core.rs"), "pub fn core_init() {}\n").unwrap();
        std::fs::write(dir.join("src/hub_a.rs"), "use crate::core::core_init;\npub fn hub_a() { core_init(); }\n").unwrap();
        std::fs::write(dir.join("src/hub_b.rs"), "use crate::core::core_init;\npub fn hub_b() { core_init(); }\n").unwrap();
        std::fs::write(dir.join("src/auth.rs"), "pub fn verify_jwt() {}\n").unwrap();
        std::fs::write(dir.join("src/session.rs"), "use crate::auth::verify_jwt;\npub fn check_session() { verify_jwt(); }\n").unwrap();

        let ctx = crate::config::load(&dir.join(".penelope"));
        let graph = FileGraph::build(&ctx, "");
        assert_eq!(graph.nodes.len(), 5);

        let global = graph.global_pagerank(PPR_ALPHA, 25);
        let auth_ppr = graph.personalized_pagerank("fix verify_jwt session");
        assert_eq!(auth_ppr.len(), 5);

        // Query-seeded PPR should rank the auth/session cluster at the top.
        let top2: Vec<&str> = auth_ppr.iter().take(2).map(|(p, _)| p.as_str()).collect();
        assert!(top2.contains(&"src/auth.rs") && top2.contains(&"src/session.rs"), "top2={top2:?} all={auth_ppr:?}");

        // Every node strictly respects the 20% global PageRank floor.
        for (path, score) in &auth_ppr {
            let idx = graph.path_to_idx[path];
            assert!(
                *score + 1e-12 >= PPR_GLOBAL_FLOOR * global[idx],
                "{path}: score {score} below 20% global floor {}",
                PPR_GLOBAL_FLOOR * global[idx]
            );
        }

        // Non-matching query falls back to global PageRank (where core.rs has the highest inbound mass).
        let unseeded = graph.personalized_pagerank("zxqv_nonexistent_token");
        assert_eq!(unseeded[0].0, "src/core.rs", "unseeded={unseeded:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_graph_lru_cache_reuses_unchanged_index_invalidates_on_change_and_bounds_to_8_entries() {
        let base = std::env::temp_dir().join(format!("penelope-repomap-lru-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let make_repo = |idx: usize, sym: &str| {
            let dir = base.join(format!("repo-{idx}"));
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("src/lib.rs"), format!("pub fn {sym}() {{}}\n")).unwrap();
            let ctx = crate::config::load(&dir.join(".penelope"));
            refresh(&ctx);
            (dir, ctx)
        };

        let (dir0, ctx0) = make_repo(0, "alpha_zero");
        let g1 = FileGraph::from_saved_index_cached(&ctx0).expect("initial graph");
        let g2 = FileGraph::from_saved_index_cached(&ctx0).expect("cached graph");
        assert!(Arc::ptr_eq(&g1, &g2), "repeated load on unchanged index must hit LRU cache");

        // Updating the source + refreshing the saved index changes mtime/len and invalidates the cache.
        std::thread::sleep(Duration::from_millis(5));
        std::fs::write(dir0.join("src/lib.rs"), "pub fn alpha_zero_updated_v2() {}\n").unwrap();
        refresh(&ctx0);
        let g3 = FileGraph::from_saved_index_cached(&ctx0).expect("refreshed graph");
        assert!(!Arc::ptr_eq(&g1, &g3), "updated index must invalidate cached FileGraph");
        assert!(g3.top_symbols("src/lib.rs", 4).iter().any(|(_, s)| s.contains("alpha_zero_updated_v2")));

        // Fill 7 more distinct repos (repos 1..=7) into the 8-entry cache, then touch repo 0 so repo 1 becomes LRU.
        let mut repos = Vec::new();
        for i in 1..=7 {
            let r = make_repo(i, &format!("sym_{i}"));
            let _ = FileGraph::from_saved_index_cached(&r.1).expect("repo graph");
            repos.push(r);
        }
        let g3_again = FileGraph::from_saved_index_cached(&ctx0).expect("still cached after 7 others");
        assert!(Arc::ptr_eq(&g3, &g3_again), "repo 0 stays in 8-entry cache and moves to MRU");

        // Adding repo 8 pushes cache past 8, evicting repo 1 (LRU) while keeping repo 0 (MRU).
        let g1_before = FileGraph::from_saved_index_cached(&repos[1].1).expect("repo 2 still cached");
        // Actually check repo 1 before touching it: repo 1 is currently at the LRU front.
        let _ = g1_before;
        let repo8 = make_repo(8, "sym_8");
        let _ = FileGraph::from_saved_index_cached(&repo8.1).expect("repo 8 graph");
        let g3_after_evict = FileGraph::from_saved_index_cached(&ctx0).expect("repo 0 survives LRU eviction");
        assert!(Arc::ptr_eq(&g3, &g3_after_evict), "recently touched repo 0 must not be evicted");

        // Cache length never exceeds FILE_GRAPH_CACHE_CAP (8).
        let len = file_graph_cache().lock().unwrap().len();
        assert!(len <= FILE_GRAPH_CACHE_CAP, "cache len {} exceeded {}", len, FILE_GRAPH_CACHE_CAP);
        clear_file_graph_cache();
        let g3_after_clear = FileGraph::from_saved_index_cached(&ctx0).expect("reloads after clear");
        assert!(!Arc::ptr_eq(&g3, &g3_after_clear), "clear_file_graph_cache must evict cached entries");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn separate_cwd_indices_do_not_clobber_each_other_and_refresh_file_updates_worktree() {
        let base = std::env::temp_dir().join(format!("penelope-repomap-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let wt = base.join("wt/subrepo");
        std::fs::create_dir_all(base.join("src")).unwrap();
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(base.join("src/root_only.rs"), "pub fn root_only_sym() {}\n").unwrap();
        std::fs::write(wt.join("src/wt_only.rs"), "pub fn wt_only_sym() {}\n").unwrap();
        let ctx = crate::config::load(&base.join(".penelope"));
        let wt_str = wt.to_string_lossy().to_string();

        let (wt_files, _) = refresh_in(&ctx, &wt_str);
        assert_eq!(wt_files, 1);
        assert!(locate_in(&ctx, "wt_only_sym", &wt_str).contains("src/wt_only.rs"));

        // Refreshing the root workspace must NOT overwrite or delete the worktree's index file.
        let _ = refresh(&ctx);
        assert!(index_path_for(&ctx, &wt).exists(), "worktree keeps its own index file");
        assert_ne!(index_path_for(&ctx, &wt), ctx.root.join(INDEX_FILE));

        // Incremental refresh_file inside the worktree updates the worktree index immediately.
        std::thread::sleep(Duration::from_millis(5));
        std::fs::write(wt.join("src/wt_only.rs"), "pub fn wt_only_sym_v2() {}\n").unwrap();
        assert!(refresh_file(&ctx, &wt.join("src/wt_only.rs"), &wt_str));
        assert!(locate_in(&ctx, "wt_only_sym_v2", &wt_str).contains("src/wt_only.rs"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
