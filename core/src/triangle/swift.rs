//! The short way of the Triangle Protocol: one worker call writes all files of a build, the harness checks them, and a
//! failed check goes back to the worker at most twice.
//!
//! Measured on 24.12.2026 with one class and its test file: the planned pipeline (skeleton, slots, gates) took 165 s,
//! 65,253 tokens and three escalations. One call to the same worker model took 8 to 17 s and 3,300 to 5,900 tokens, and
//! 9 of 9 results passed. The planned pipeline stays for local models, which need small slots.
//!
//! The lead writes only what the person's message does not say: the worker gets that message word for word. Several
//! independent parts run at the same time. Files are written with `files::write` and `files::edit`, so the undo
//! folder, the path rules and the approvals hold, and nothing is committed.

use crate::config::Ctx;
use crate::triangle::backend::{ChatMessage, CompletionRequest, LtpInferenceBackend};
use crate::triangle::roles::{TriangleRole, UtisShield};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

/// Calls that may follow a failed check.
const REPAIRS: u32 = 2;
/// Parts that run at the same time.
const PARALLEL: usize = 6;
const FILE_CHARS: usize = 16_000;
const CONTEXT_CHARS: usize = 48_000;
const REQUEST_CHARS: usize = 8_000;

/// Style, tone, audience and response of the COSTAR order; context and objective come with the call (`prompt`).
const SYSTEM: &str = "You write code for a lead developer. You get CONTEXT (files of the project, the request) and OBJECTIVE (your task). \
STYLE: that of the shown files. TONE: none, no words around the code. AUDIENCE: a lead who runs the check, not the code by hand. RESPONSE: only file \
blocks, no other words and no code fences.
A new file, or a short file you replace as a whole:
=== FILE path ===
the whole content
=== END ===
A change to a file you were shown:
=== EDIT path ===
<<<<<<< OLD
lines copied exactly from the file
=======
the new lines
>>>>>>> NEW
=== END ===
An EDIT block may hold several OLD/NEW pairs. Paths are relative to the project. Write every function completely, no \
placeholder and no TODO. Follow the style of the shown files. Change only what the task asks for. A test checks every rule \
of the task with values a reader can work out in one step; leave out an expected value you would have to calculate.";

/// One piece of work with the files the worker sees for it. A file may name lines: `src/a.rs:120-180`.
#[derive(Debug, Clone, Default)]
pub struct Part {
    pub task: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Build {
    pub parts: Vec<Part>,
    /// What the person wrote. The worker gets it as background, the part says what to do.
    pub request: String,
    pub check_cmd: String,
    pub overwrite: bool,
    /// Per part the folder below the project that its worker writes in; missing or empty is the project.
    pub dirs: Vec<String>,
}

impl Build {
    fn dir(&self, part: usize) -> &str {
        self.dirs.get(part).map(String::as_str).unwrap_or("")
    }

    /// The folder all parts share, or the project.
    fn common_dir(&self) -> &str {
        let first = self.dir(0);
        if (1..self.parts.len()).all(|i| self.dir(i) == first) { first } else { "" }
    }
}

#[derive(Debug, Clone)]
enum Block {
    File { path: String, text: String },
    Edit { path: String, pairs: Vec<(String, String)> },
}

impl Block {
    fn path(&self) -> &str {
        match self { Block::File { path, .. } | Block::Edit { path, .. } => path }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub ok: bool,
    /// Path and what happened to it: `new, 62 lines` or `edited`.
    pub files: Vec<(String, String)>,
    /// The command that decided, empty when only the syntax was checked.
    pub check: String,
    pub trouble: String,
    pub calls: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub seconds: f64,
    /// Folder of `files` below the project, set when the paths are relative to `target_dir`.
    pub prefix: String,
    /// Folder below the project the check of the lead ran in, empty for the project.
    pub ran_in: String,
    /// The check ran in a folder that holds none of the written files, so it proves nothing about them.
    pub elsewhere: bool,
    /// Files that a path rule kept out of the worker prompts.
    pub withheld: Vec<String>,
    /// Parts that were wrong after the first answer, and at the end.
    pub repaired: usize,
    pub wrong: usize,
}

/// A path of the answer as a path below the project: relative, no `..`, no hidden folder.
fn safe_rel(raw: &str) -> Option<String> {
    let clean = raw.trim().trim_matches(|c| matches!(c, '`' | '"' | '\'')).trim_start_matches("./").replace('\\', "/");
    let ok = !clean.is_empty() && Path::new(&clean).components().all(|c| match c {
        Component::Normal(p) => !matches!(p.to_string_lossy().as_ref(), ".git" | ".penelope"),
        _ => false,
    });
    ok.then_some(clean)
}

/// The path of an answer as a path below the project for a worker in `dir`. A path that already starts with `dir`, or
/// that names a file the worker was shown, stays as it is. Nothing leaves the project, also not through a symlink.
fn placed(root: &Path, dir: &str, shown: &[String], raw: &str) -> Option<String> {
    let clean = raw.trim().trim_matches(|c| matches!(c, '`' | '"' | '\''));
    let real_root = root.canonicalize().ok()?;
    let below = match Path::new(clean).is_absolute() {
        true => Path::new(clean).strip_prefix(root).or_else(|_| Path::new(clean).strip_prefix(&real_root)).ok()?.to_str()?,
        false => clean,
    };
    let rel = safe_rel(below)?;
    let rel = if dir.is_empty() || Path::new(&rel).starts_with(dir) || shown.contains(&rel) { rel } else { format!("{}/{}", dir, rel) };
    crate::files::real_target(&root.join(&rel)).starts_with(&real_root).then_some(rel)
}

/// The folder of a leading `cd <dir> &&`.
fn cd_of(command: &str) -> Option<&str> {
    let rest = command.trim_start().strip_prefix("cd ")?.trim_start();
    let (dir, after) = match rest.chars().next()? {
        q @ ('"' | '\'') => rest[1..].split_once(q)?,
        _ => rest.split_at(rest.find(|c: char| c.is_whitespace() || matches!(c, ';' | '&'))?),
    };
    let after = after.trim_start();
    (after.starts_with("&&") || after.starts_with(';')).then_some(dir)
}

fn plain(rel: &str) -> bool {
    Path::new(rel).components().all(|c| matches!(c, Component::Normal(_)))
}

/// The nearest git repo below `project` that holds `rel`.
fn nested_repo(project: &Path, rel: &str) -> Option<String> {
    let path = with_lines(rel).0;
    if !plain(path) { return None; }
    let repo = Path::new(path).ancestors().find(|a| !a.as_os_str().is_empty() && project.join(a).join(".git").exists())?;
    let inside = project.join(repo).canonicalize().ok()?.starts_with(project.canonicalize().ok()?);
    inside.then(|| repo.to_string_lossy().to_string())
}

/// Reads from the context files and the leading `cd` of the check which folder below the project each part works in,
/// and writes the context files as paths below the project. Without a clear answer a part stays in the project.
pub fn set_folders(project: &Path, a: &Value, build: &mut Build) {
    let Ok(real) = project.canonicalize() else { return };
    let cd = cd_of(&build.check_cmd).and_then(|d| {
        let dir = project.join(d).canonicalize().ok().filter(|p| p.is_dir())?;
        Some(dir.strip_prefix(&real).ok()?.to_string_lossy().to_string())
    });
    let below = |raw: &str| -> String {
        let p = Path::new(raw);
        if let Ok(rest) = p.strip_prefix(project).or_else(|_| p.strip_prefix(&real)) { return rest.to_string_lossy().to_string(); }
        let raw = raw.trim_start_matches("./");
        match &cd {
            Some(d) if !d.is_empty() && !project.join(with_lines(raw).0).exists() && project.join(d).join(with_lines(raw).0).exists() => format!("{}/{}", d, raw),
            _ => raw.to_string(),
        }
    };
    let top: Vec<String> = list(&a["files"]).iter().map(|f| below(f)).collect();
    let mut hints: Vec<Vec<String>> = Vec::new();
    for part in &mut build.parts {
        part.files = part.files.iter().map(|f| below(f)).collect();
        let own: Vec<String> = part.files.iter().filter(|f| !top.contains(f)).cloned().collect();
        hints.push(if own.is_empty() { part.files.clone() } else { own });
    }
    let repos: Vec<Option<String>> = hints.iter().map(|h| {
        let first = nested_repo(project, h.first()?)?;
        h.iter().all(|f| nested_repo(project, f).as_ref() == Some(&first)).then_some(first)
    }).collect();
    // Parts in different repos cannot all agree with one `cd`, so it says nothing about them.
    let apart = repos.iter().flatten().any(|r| Some(r) != repos.iter().flatten().next());
    build.dirs = hints.iter().zip(repos).map(|(h, repo)| match (&cd, repo) {
        (None, repo) => repo,
        (Some(_), repo) if apart => repo,
        (Some(d), _) if h.is_empty() => Some(d.clone()),
        (Some(d), Some(r)) => Path::new(d).starts_with(&r).then_some(r),
        (Some(d), None) => h.iter().all(|f| plain(with_lines(f).0) && Path::new(f).starts_with(d)).then(|| d.clone()),
    }.unwrap_or_default()).collect();
}

/// The text of a block without a code fence the model put around it, and with one line end at the end.
fn unfence(text: &str) -> String {
    let t = text.trim_matches('\n');
    let mut lines: Vec<&str> = t.lines().collect();
    if lines.len() >= 2 && lines[0].starts_with("```") && lines[lines.len() - 1].trim() == "```" {
        lines.remove(0);
        lines.pop();
    }
    let body = lines.join("\n");
    if body.is_empty() { body } else { format!("{}\n", body) }
}

fn pairs_of(body: &str) -> Vec<(String, String)> {
    let (mut pairs, mut old, mut new, mut at) = (Vec::new(), Vec::new(), Vec::new(), 0u8);
    for line in body.lines() {
        match at {
            0 if line.starts_with("<<<<<<<") => { old.clear(); new.clear(); at = 1; }
            1 if line.trim_end() == "=======" => at = 2,
            2 if line.starts_with(">>>>>>>") => { pairs.push((old.join("\n"), new.join("\n"))); at = 0; }
            1 => old.push(line),
            2 => new.push(line),
            _ => {}
        }
    }
    pairs
}

/// The file blocks of an answer. A missing `=== END ===` ends at the next block or at the end of the answer.
fn blocks_of(answer: &str) -> Vec<Block> {
    let head = |line: &str| -> Option<(bool, String)> {
        let inner = line.trim().strip_prefix("===")?.strip_suffix("===")?.trim();
        let (kind, path) = inner.split_once(' ')?;
        match kind { "FILE" => Some((false, path.trim().to_string())), "EDIT" => Some((true, path.trim().to_string())), _ => None }
    };
    let mut out = Vec::new();
    let mut open: Option<(bool, String, Vec<&str>)> = None;
    let close = |open: &mut Option<(bool, String, Vec<&str>)>, out: &mut Vec<Block>| {
        if let Some((edit, path, lines)) = open.take() {
            let body = lines.join("\n");
            out.push(if edit { Block::Edit { path, pairs: pairs_of(&body) } } else { Block::File { path, text: unfence(&body) } });
        }
    };
    for line in answer.lines() {
        if let Some((edit, path)) = head(line) {
            close(&mut open, &mut out);
            open = Some((edit, path, Vec::new()));
        } else if line.trim() == "=== END ===" {
            close(&mut open, &mut out);
        } else if let Some((_, _, lines)) = open.as_mut() {
            lines.push(line);
        }
    }
    close(&mut open, &mut out);
    out
}

fn cut(text: &str, max: usize) -> &str {
    text.char_indices().nth(max).map(|(i, _)| &text[..i]).unwrap_or(text)
}

/// `src/a.rs:120-180` as path and line range.
fn with_lines(raw: &str) -> (&str, Option<(usize, usize)>) {
    if let Some((path, range)) = raw.rsplit_once(':') {
        let mut n = range.splitn(2, '-').map(|p| p.trim().parse::<usize>());
        if let Some(Ok(a)) = n.next() {
            let b = match n.next() { Some(Ok(b)) => b, _ => a };
            return (path, Some((a.max(1), b.max(a))));
        }
    }
    (raw, None)
}

/// True when the privacy policy or the protected paths refuse this file: it goes into no worker prompt.
pub(crate) fn withheld(ctx: &Ctx, path: &Path) -> bool {
    let real = crate::files::real_target(path);
    crate::policy::is_path_blocked(ctx, path) || crate::policy::is_path_blocked(ctx, &real) || crate::protect::is_protected_path(ctx, &real)
}

/// `safe_rel` for reading: a hidden folder may be named, so that the refusal of its file is reported.
fn read_inside(ctx: &Ctx, root: &Path, rel: &str, kept_out: &mut Vec<String>) -> Option<String> {
    let rel = rel.trim().trim_start_matches("./");
    if rel.is_empty() || !Path::new(rel).components().all(|c| matches!(c, Component::Normal(_))) { return None; }
    let path = root.join(rel);
    if path.is_file() && withheld(ctx, &path) {
        if !kept_out.iter().any(|k| k == rel) { kept_out.push(rel.to_string()); }
        return None;
    }
    let rel = safe_rel(rel)?;
    let real = root.join(rel).canonicalize().ok()?;
    if !real.starts_with(root.canonicalize().ok()?) || !real.is_file() { return None; }
    std::fs::read_to_string(real).ok()
}

/// Words of a text that name an existing file of the project.
fn named_files(ctx: &Ctx, root: &Path, dir: &str, text: &str, kept_out: &mut Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let w = word.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '`')).trim_end_matches('.');
        if !w.contains('.') { continue; }
        let inner = (!dir.is_empty() && !Path::new(w).starts_with(dir)).then(|| format!("{}/{}", dir, w));
        for name in inner.into_iter().chain([w.to_string()]) {
            if out.contains(&name) { break; }
            if read_inside(ctx, root, &name, kept_out).is_some() { out.push(name); break; }
        }
    }
    out
}

fn is_test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    name.starts_with("test_") || name.contains(".test.") || name.contains(".spec.") || name.contains("_test.")
}

/// The files a worker sees: the named ones, then one short test of the project when the task asks for a test and none
/// is shown yet, so the new test follows the style of the others.
fn context(ctx: &Ctx, root: &Path, dir: &str, build: &Build, part: &Part, tree: &[String], kept_out: &mut Vec<String>, seen: &mut Vec<String>) -> String {
    let mut names = part.files.clone();
    let mut found = named_files(ctx, root, dir, &part.task, kept_out);
    found.extend(named_files(ctx, root, dir, &build.request, kept_out));
    for n in found {
        if !names.iter().any(|x| with_lines(x).0 == n) { names.push(n); }
    }
    let wants_test = part.task.to_ascii_lowercase().contains("test") || build.request.to_ascii_lowercase().contains("test");
    if wants_test && !names.iter().any(|n| is_test_path(with_lines(n).0)) {
        let short = tree.iter().filter(|p| is_test_path(p))
            .filter_map(|p| std::fs::metadata(root.join(p)).ok().map(|m| (m.len(), p))).filter(|(n, _)| *n > 80).min();
        if let Some((_, p)) = short { names.push(p.clone()); }
    }
    let mut out = String::new();
    for name in names {
        let (path, lines) = with_lines(&name);
        let Some(text) = read_inside(ctx, root, path, kept_out) else { continue };
        let shown = match lines {
            Some((a, b)) => text.lines().skip(a - 1).take(b + 1 - a).collect::<Vec<_>>().join("\n"),
            None if text.chars().count() > FILE_CHARS => format!("{}\n[the file goes on]", cut(&text, FILE_CHARS)),
            None => text,
        };
        if out.chars().count() + shown.chars().count() > CONTEXT_CHARS { break; }
        let part_of = lines.map(|(a, b)| format!(", lines {} to {}", a, b)).unwrap_or_default();
        out.push_str(&format!("=== {}{} ===\n{}\n", path, part_of, shown.trim_end()));
        seen.push(path.to_string());
    }
    out
}

fn folder_note(dir: &str) -> String {
    if dir.is_empty() { return String::new(); }
    format!("The work is in the folder {dir}/ of the project. Every path you write starts with {dir}/, for example {dir}/src/name.\n\n")
}

fn prompt(build: &Build, part: &Part, dir: &str, shown: &str, tree: &[String]) -> String {
    let mut context = folder_note(dir);
    if !shown.is_empty() { context.push_str(&format!("Files of the project:\n{}\n", shown)); }
    if !tree.is_empty() { context.push_str(&format!("Other paths: {}\n\n", tree.join(", "))); }
    let request = crate::orient::request_once(&build.request, &part.task);
    if !request.is_empty() { context.push_str(&format!("What the person asked for, word for word:\n{}\n", cut(&request, REQUEST_CHARS))); }
    let mut p = crate::orient::order(&context, &format!("Your task:\n{}", part.task.trim()));
    if build.parts.len() > 1 {
        // Each worker knows what the others write, so a rectangle takes the point class of the part next to it.
        p.push_str("Do only your task. Other workers write these parts at the same time; import from them and take their types, never write their files:\n");
        for other in build.parts.iter().filter(|o| !std::ptr::eq(*o, part)).take(12) {
            p.push_str(&format!("- {}{}\n", cut(other.task.trim(), 400), if other.files.is_empty() { String::new() } else { format!(" ({})", other.files.join(", ")) }));
        }
    }
    p
}

struct Reply { blocks: Vec<Block>, tokens_in: u64, tokens_out: u64 }

/// One worker call. Secrets and personal data leave masked and come back restored.
fn ask(backend: &dyn LtpInferenceBackend, shield: &UtisShield, role: TriangleRole, text: &str) -> Result<Reply, String> {
    let masked = shield.sanitize_for_cloud(&json!(text));
    let sent = backend.complete(&CompletionRequest {
        role,
        system: SYSTEM.to_string(),
        messages: vec![ChatMessage::user(masked.value.as_str().unwrap_or(text))],
        assistant_prefill: None,
        stop: vec![],
        max_tokens: 32_000,
        temperature: 0.0,
        latent_plug_id: None,
    });
    let back = sent.map(|r| {
        let plain = shield.restore_for_local(&masked.redaction_id, &json!(r.text));
        Reply { blocks: blocks_of(plain.as_str().unwrap_or(&r.text)), tokens_in: r.in_tokens, tokens_out: r.out_tokens }
    });
    shield.evict(&masked.redaction_id);
    back
}

/// Writes the blocks. Returns what happened per file and the refusals.
fn apply(ctx: &Ctx, root: &Path, build: &Build, blocks: &[Block], mine: &[(String, String)], piece: &mut Piece) -> Vec<String> {
    let cwd = root.to_string_lossy().to_string();
    let mut trouble = Vec::new();
    for b in blocks {
        let Some(rel) = placed(root, &piece.dir, &piece.shown, b.path()) else {
            trouble.push(format!("{}: the path must be relative and inside the project", b.path()));
            continue;
        };
        let exists = root.join(&rel).exists();
        let said = match b {
            Block::File { text, .. } => {
                if text.trim().is_empty() { trouble.push(format!("{}: the block is empty", rel)); continue; }
                if exists && !build.overwrite && !mine.iter().any(|(p, _)| *p == rel) {
                    trouble.push(format!("{}: the file exists; change it with an EDIT block", rel));
                    piece.refused.push(rel);
                    continue;
                }
                crate::files::write(ctx, &rel, text, &cwd)
            }
            Block::Edit { pairs, .. } => {
                if pairs.is_empty() { trouble.push(format!("{}: the EDIT block holds no OLD/NEW pair", rel)); continue; }
                let list: Vec<crate::files::Replacement> = pairs.iter().map(|(o, n)| (o.clone(), n.clone(), false)).collect();
                crate::files::edit(ctx, &rel, &list, &cwd)
            }
        };
        if !said.starts_with("done") { trouble.push(format!("{}: {}", rel, cut(&said, 600))); continue; }
        let lines = std::fs::read_to_string(root.join(&rel)).map(|t| t.lines().count()).unwrap_or(0);
        let what = if exists && !mine.iter().any(|(p, w)| *p == rel && w.starts_with("new")) { format!("changed, {} lines", lines) } else { format!("new, {} lines", lines) };
        match piece.files.iter_mut().find(|(p, _)| *p == rel) { Some(d) => d.1 = what, None => piece.files.push((rel, what)) }
    }
    trouble
}

/// The command that checks a build when the lead names none: the test files the worker wrote.
fn own_check(root: &Path, at: &str, files: &[(String, String)]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut node: Vec<String> = Vec::new();
    for (path, _) in files.iter().filter(|(p, _)| is_test_path(p)) {
        let from_at = match Path::new(path).strip_prefix(at) {
            Ok(rest) => rest.to_string_lossy().to_string(),
            Err(_) => root.join(path).to_string_lossy().to_string(),
        };
        let quoted = crate::platform::shell_quote(&from_at);
        let python = crate::platform::PYTHON;
        match path.rsplit('.').next().unwrap_or("") {
            "py" => {
                let text = std::fs::read_to_string(root.join(path)).unwrap_or_default();
                let runs_itself = text.contains("__main__") || !text.contains("def test_");
                parts.push(if text.contains("import pytest") || !runs_itself { format!("{} -B -m pytest -q {}", python, quoted) }
                    else { format!("{} -B {}", python, quoted) });
            }
            "js" | "mjs" | "cjs" => node.push(quoted),
            _ => {}
        }
    }
    if !node.is_empty() { parts.push(format!("node --test {}", node.join(" "))); }
    parts.join(" && ")
}

/// Syntax of every written file, then `command` (or the tests among the files) through the same rules as the `run` tool.
/// `Ok` holds what was checked, `Err` the failure for the worker. `syntax_only` leaves the tests out.
fn check(ctx: &Ctx, root: &Path, at: &str, command: &str, syntax_only: bool, files: &[(String, String)]) -> Result<String, String> {
    for (path, _) in files {
        if let Err(e) = crate::triangle::ast_patch::validate_syntax_file(&root.join(path)) {
            return Err(format!("{} does not parse:\n{}", path, cut(&e, 1500)));
        }
    }
    let cmd = if syntax_only { String::new() } else if command.is_empty() { own_check(root, at, files) } else { command.to_string() };
    if cmd.is_empty() { return Ok(String::new()); }
    let said = crate::tools::run(ctx, &cmd, "", &root.join(at).to_string_lossy());
    if said.starts_with("exit code 0") { return Ok(cmd); }
    if !said.starts_with("exit code") { return Ok(format!("[not run] {}: {}", cmd, cut(&said, 300))); }
    let tail: Vec<char> = said.chars().rev().take(2400).collect();
    Err(format!("`{}` failed:\n{}", cmd, tail.into_iter().rev().collect::<String>()))
}

fn repair_prompt(ctx: &Ctx, root: &Path, dir: &str, build: &Build, tasks: &str, files: &[(String, String)], refused: &[String], trouble: &str) -> String {
    let mut p = folder_note(dir);
    // A file the worker tried to replace is shown, so that its next answer can edit it.
    let unwritten = refused.iter().filter(|r| !files.iter().any(|(f, _)| f == *r));
    for path in files.iter().map(|(f, _)| f).chain(unwritten) {
        if let Some(text) = read_inside(ctx, root, path, &mut Vec::new()) { p.push_str(&format!("=== {} ===\n{}\n", path, cut(&text, FILE_CHARS).trim_end())); }
    }
    let request = crate::orient::request_once(&build.request, tasks);
    let request = if request.is_empty() { request } else { format!("What the person asked for:\n{}\n\n", cut(&request, REQUEST_CHARS)) };
    format!("Files as they are now:\n{}\n{}The task:\n{}\n\nThe check found this:\n{}\n\nFirst write at most 6 short lines: \
what the task demands at the failing line, worked out by hand, and which side is wrong, the code or the test. Then EDIT blocks for the \
lines that change. A test that contradicts the task is the side to fix.", p, request, tasks, trouble)
}

/// One part of a build on its way: the files its worker wrote and what is wrong with them.
#[derive(Default)]
struct Piece {
    files: Vec<(String, String)>,
    trouble: String,
    lost: bool,
    dir: String,
    /// Files in the prompt of this worker.
    shown: Vec<String>,
    /// Existing files its worker tried to replace.
    refused: Vec<String>,
}

/// Runs worker calls at the same time and keeps their order.
fn ask_all(backend: &dyn LtpInferenceBackend, shield: &UtisShield, role: TriangleRole, texts: &[String]) -> Vec<Result<Reply, String>> {
    let mut all = Vec::new();
    for group in texts.chunks(PARALLEL) {
        all.extend(std::thread::scope(|s| {
            let running: Vec<_> = group.iter().map(|t| s.spawn(|| ask(backend, shield, role, t))).collect();
            running.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("the worker call ended early".to_string()))).collect::<Vec<_>>()
        }));
    }
    all
}

pub fn run(ctx: &Ctx, backend: &dyn LtpInferenceBackend, root: &Path, build: &Build) -> Result<Outcome, String> {
    if build.parts.is_empty() || build.parts.iter().any(|p| p.task.trim().is_empty()) {
        return Err("triangle_build needs a task".to_string());
    }
    let root = &build_root(ctx, root)?;
    let started = Instant::now();
    let shield = UtisShield::new();
    let mut out = Outcome::default();
    let mut prompts: Vec<String> = Vec::new();
    let mut pieces: Vec<Piece> = Vec::new();
    for (i, part) in build.parts.iter().enumerate() {
        let dir = build.dir(i).to_string();
        let mut tree = crate::files::workspace_files(&root.join(&dir).to_string_lossy(), 60);
        tree.retain(|p| !p.starts_with('.'));
        if !dir.is_empty() { tree = tree.iter().map(|p| format!("{}/{}", dir, p)).collect(); }
        let mut shown = Vec::new();
        let text = context(ctx, root, &dir, build, part, &tree, &mut out.withheld, &mut shown);
        prompts.push(prompt(build, part, &dir, &text, &tree));
        pieces.push(Piece { dir, shown, ..Piece::default() });
    }
    let mut lost = Vec::new();
    for (r, piece) in ask_all(backend, &shield, TriangleRole::Telemach, &prompts).into_iter().zip(pieces.iter_mut()) {
        out.calls += 1;
        match r {
            Ok(r) => {
                out.tokens_in += r.tokens_in;
                out.tokens_out += r.tokens_out;
                piece.lost = r.blocks.is_empty();
                if piece.lost { lost.push("a worker answered without a file block".to_string()); }
                piece.trouble = apply(ctx, root, build, &r.blocks, &[], piece).join("\n");
            }
            Err(e) => { piece.lost = true; lost.push(e); }
        }
    }
    if pieces.iter().all(|p| p.lost) { return Err(lost.join("; ")); }
    let named = !build.check_cmd.trim().is_empty();
    let several = pieces.len() > 1;
    // The command of the lead runs in the folder of the build unless it goes there itself.
    let lead = build.check_cmd.trim();
    let common = build.common_dir();
    let lead_at = if cd_of(lead).is_none() && !lead.contains(&format!("{}/", common)) { common } else { "" };
    for round in 0..=REPAIRS {
        let mut checked: Vec<String> = Vec::new();
        for p in pieces.iter_mut().filter(|p| !p.lost && p.trouble.is_empty()) {
            // The command of the lead covers all parts. Without one each part runs the tests it wrote.
            match check(ctx, root, &p.dir, "", named, &p.files) {
                Ok(cmd) => if !cmd.is_empty() { checked.push(cmd) },
                Err(e) => p.trouble = e,
            }
        }
        let all: Vec<(String, String)> = pieces.iter().flat_map(|p| p.files.iter().cloned()).collect();
        let mut whole = String::new();
        if named && pieces.iter().all(|p| p.trouble.is_empty()) {
            match check(ctx, root, lead_at, lead, false, &all) {
                Ok(cmd) => checked = vec![cmd],
                Err(e) => {
                    // Which part is it? Its own tests tell; without a hint one worker sees all files.
                    if several { for p in pieces.iter_mut().filter(|p| !p.lost) { if let Err(own) = check(ctx, root, &p.dir, "", false, &p.files) { p.trouble = own; } } }
                    if pieces.iter().all(|p| p.trouble.is_empty()) { whole = e; }
                }
            }
        }
        let wrong = if whole.is_empty() { pieces.iter().filter(|p| p.lost || !p.trouble.is_empty()).count() } else { pieces.len() };
        if round == 0 { out.repaired = wrong; }
        out.wrong = wrong;
        out.trouble = pieces.iter().map(|p| p.trouble.as_str()).chain([whole.as_str()]).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
        if let Some(log) = std::env::var_os("PENELOPE_BUILD_LOG").filter(|_| !out.trouble.is_empty()) {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
                let _ = writeln!(f, "{}", json!({"round": round, "parts": pieces.len(), "wrong": wrong, "trouble": cut(&out.trouble, 1500), "root": root.to_string_lossy()}));
            }
        }
        if out.trouble.is_empty() {
            out.ok = lost.is_empty();
            out.check = checked.join(" && ");
            break;
        }
        if round == REPAIRS { break; }
        // Only the parts with a failure go back, at the same time. The last try gets the next stronger model.
        let role = if round + 1 == REPAIRS { TriangleRole::CloudWorker } else { TriangleRole::Telemach };
        let open: Vec<usize> = (0..pieces.len()).filter(|&i| !pieces[i].trouble.is_empty()).collect();
        let texts: Vec<String> = if whole.is_empty() {
            open.iter().map(|&i| repair_prompt(ctx, root, &pieces[i].dir, build, build.parts[i].task.trim(), &pieces[i].files, &pieces[i].refused, &pieces[i].trouble)).collect()
        } else {
            let tasks = build.parts.iter().map(|t| t.task.trim()).collect::<Vec<_>>().join("\n");
            let refused: Vec<String> = pieces.iter().flat_map(|p| p.refused.iter().cloned()).collect();
            vec![repair_prompt(ctx, root, common, build, &tasks, &all, &refused, &whole)]
        };
        let mut moved = false;
        for (n, reply) in ask_all(backend, &shield, role, &texts).into_iter().enumerate() {
            out.calls += 1;
            let piece = &mut pieces[if whole.is_empty() { open[n] } else { 0 }];
            match reply {
                Ok(r) => {
                    out.tokens_in += r.tokens_in;
                    out.tokens_out += r.tokens_out;
                    if r.blocks.is_empty() { continue; }
                    moved = true;
                    piece.trouble = apply(ctx, root, build, &r.blocks, &all, piece).join("\n");
                }
                Err(e) => out.trouble.push_str(&format!("\nThe repair call failed: {}", e)),
            }
        }
        if !moved { break; }
    }
    for p in pieces { for f in p.files { if let Some(old) = out.files.iter_mut().find(|(n, _)| *n == f.0) { old.1 = f.1; } else { out.files.push(f); } } }
    if !lost.is_empty() { out.trouble = format!("{}{}A part was not written: {}", out.trouble, if out.trouble.is_empty() { "" } else { "\n" }, lost.join("; ")); }
    if named && !out.check.is_empty() && !out.check.starts_with("[not run]") && !out.files.is_empty() {
        let at = root.join(lead_at);
        let ran = cd_of(lead).map(|d| at.join(d)).unwrap_or(at);
        if let (Ok(ran), Ok(base)) = (ran.canonicalize(), root.canonicalize()) {
            // A check in `tests/` or `core/` speaks for its whole repo; without a repo only for the files below it.
            let repo = |p: &Path| p.ancestors().find(|a| a.join(".git").exists()).map(Path::to_path_buf);
            let about = |f: &Path| f.starts_with(&ran) || repo(&ran).is_some_and(|r| repo(f) == Some(r));
            out.elsewhere = !out.files.iter().any(|(p, _)| root.join(p).canonicalize().is_ok_and(|f| about(&f)));
            out.ran_in = ran.strip_prefix(&base).unwrap_or(&ran).to_string_lossy().to_string();
        }
    }
    out.seconds = started.elapsed().as_secs_f64();
    Ok(out)
}

/// The folder a build reads, writes and checks: with `edit_policy: "worktree"` the same folder in the turn worktree.
pub fn build_root(ctx: &Ctx, root: &Path) -> Result<PathBuf, String> {
    if !crate::isolated::active(ctx) { return Ok(root.to_path_buf()); }
    let dir = PathBuf::from(crate::isolated::redirect_cwd(ctx, ctx.cfg["_session"].as_str(), &root.to_string_lossy())?);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    Ok(dir)
}

/// The answer the lead reads: files with their signatures, what was checked, and what is open.
pub fn report(root: &Path, worker: &str, o: &Outcome) -> String {
    let passed = if o.ok && !o.elsewhere && !o.check.is_empty() && !o.check.starts_with("[not run]") { ", check passed" } else { "" };
    let mut t = format!("{} by {} in {} call{}, {:.0} s{}.\n", if o.ok { "Built" } else { "NOT finished" }, worker, o.calls, if o.calls == 1 { "" } else { "s" }, o.seconds, passed);
    for (path, what) in &o.files {
        let text = std::fs::read_to_string(root.join(path)).unwrap_or_default();
        let names = if is_test_path(path) { Vec::new() } else { crate::triangle::dag::extract_public_exports(&text, path.rsplit('.').next().unwrap_or("")) };
        let names = if names.is_empty() { String::new() } else { format!(": {}", cut(&names.join("; "), 700)) };
        t.push_str(&format!("{} ({}){}\n", Path::new(&o.prefix).join(path).display(), what, names));
    }
    if !o.withheld.is_empty() { t.push_str(&format!("Not read, a path rule keeps it from models: {}\n", o.withheld.join(", "))); }
    let folder = |rel: &str| {
        let rel = Path::new(&o.prefix).join(rel).to_string_lossy().trim_end_matches('/').to_string();
        if rel.is_empty() { "the project folder".to_string() } else { format!("{}/", rel) }
    };
    if o.ok && o.elsewhere {
        let mut to: Vec<String> = o.files.iter().map(|(p, _)| folder(&Path::new(p).parent().unwrap_or(Path::new("")).to_string_lossy())).collect();
        to.sort();
        to.dedup();
        t.push_str(&format!("Every file parses. `{}` ran in {}, but the files were written to {}: the check says nothing about them.", o.check, folder(&o.ran_in), to.join(", ")));
    } else if o.ok {
        t.push_str(&match o.check.as_str() {
            "" => "Checked: every file parses. No test ran.".to_string(),
            c if c.starts_with("[not run]") => format!("Every file parses. The check was {}", c),
            c => {
                let at = if o.ran_in.is_empty() { String::new() } else { format!(" in {}", folder(&o.ran_in)) };
                format!("Checked: every file parses and `{}` passed{}. The files are done; reading or testing them again adds nothing.", c, at)
            }
        });
    } else {
        t.push_str(&format!("Open:\n{}\nThe files stay as they are. Fix the named lines with `edit`; the same build again gives the same result.", cut(&o.trouble, 2600)));
    }
    t
}

/// File names of a tool argument: a list, a JSON list in a string, or one name.
fn list(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) if s.trim().starts_with('[') => serde_json::from_str(s).unwrap_or_default(),
        Value::String(s) if !s.trim().is_empty() => vec![s.trim().to_string()],
        Value::Array(l) => l.iter().filter_map(|x| x.as_str().or_else(|| x["path"].as_str()).map(str::to_string)).collect(),
        _ => Vec::new(),
    }
}

/// The build of a tool call: `task` with `files`, or `parts` for work that runs at the same time.
pub fn from_args(a: &Value, request: &str) -> Build {
    let owned;
    let parts = match &a["parts"] {
        Value::String(s) => { owned = serde_json::from_str::<Value>(s).unwrap_or(Value::Null); &owned }
        v => v,
    };
    let (task, files) = (a["task"].as_str().unwrap_or("").trim().to_string(), list(&a["files"]));
    let mut all: Vec<Part> = parts.as_array().into_iter().flatten().filter_map(|p| {
        let own = p.as_str().or_else(|| p["task"].as_str()).unwrap_or("").trim();
        if own.is_empty() { return None; }
        let mut f = list(&p["files"]);
        for x in &files { if !f.contains(x) { f.push(x.clone()); } }
        Some(Part { task: if task.is_empty() { own.to_string() } else { format!("{}\n{}", task, own) }, files: f })
    }).collect();
    if all.is_empty() { all.push(Part { task, files }); }
    Build { parts: all, request: request.to_string(), check_cmd: a["check_cmd"].as_str().unwrap_or("").to_string(), overwrite: a["overwrite_existing"].as_bool().unwrap_or(false), dirs: Vec::new() }
}

/// True when a Telemach model on this PC does the coding. It needs small slots, so it keeps the planned pipeline.
pub fn planned(ctx: &Ctx) -> bool {
    use crate::triangle::router::{probe_local_specialists, worker_mode_from_ctx, TriangleWorkerMode};
    matches!(worker_mode_from_ctx(ctx), TriangleWorkerMode::Ask | TriangleWorkerMode::LocalBoth) && probe_local_specialists(ctx).telemach_online
}

/// The folder a build works in: the project, or `target_dir` below it.
pub fn work_root(project: &Path, target_dir: &str) -> Result<PathBuf, String> {
    let rel = target_dir.trim();
    if rel.is_empty() || rel == "." { return Ok(project.to_path_buf()); }
    let refused = || format!("NOT built. target_dir '{}' must be a relative path inside the project.", rel);
    let clean = safe_rel(rel).ok_or_else(refused)?;
    let dir = project.join(clean);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {}", rel, e))?;
    let (real, base) = (dir.canonicalize().map_err(|e| e.to_string())?, project.canonicalize().map_err(|e| e.to_string())?);
    if real.starts_with(base) { Ok(dir) } else { Err(refused()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triangle::backend::CompletionResponse;
    use std::sync::Mutex;

    struct Fake { answers: Mutex<Vec<String>>, seen: Mutex<Vec<String>> }
    impl Fake {
        fn new(answers: &[&str]) -> Self { Fake { answers: Mutex::new(answers.iter().rev().map(|s| s.to_string()).collect()), seen: Mutex::new(Vec::new()) } }
    }
    impl LtpInferenceBackend for Fake {
        fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
            self.seen.lock().unwrap().push(req.messages[0].content.clone());
            let text = self.answers.lock().unwrap().pop().ok_or("no answer left")?;
            Ok(CompletionResponse { text, finish_reason: "stop".into(), in_tokens: 10, out_tokens: 5, latency_ms: 1, is_local: false })
        }
    }

    fn project(tag: &str) -> (PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("swift-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        let ctx = Ctx { root: dir.join(".penelope"), cfg: json!({"edit_policy": "all", "run_policy": "all", "gates": "off"}) };
        (dir, ctx)
    }

    fn build(task: &str) -> Build { Build { parts: vec![Part { task: task.into(), files: vec![] }], ..Build::default() } }

    #[test]
    fn blocks_are_read_with_fences_missing_ends_and_several_pairs() {
        let b = blocks_of("words\n=== FILE a.py ===\n```python\nx = 1\n```\n=== EDIT b/c.py ===\n<<<<<<< OLD\none\n=======\ntwo\n>>>>>>> NEW\n<<<<<<< OLD\nthree\n=======\n>>>>>>> NEW\n=== END ===\n");
        assert_eq!(b.len(), 2);
        assert!(matches!(&b[0], Block::File { path, text } if path == "a.py" && text == "x = 1\n"), "{:?}", b[0]);
        assert!(matches!(&b[1], Block::Edit { path, pairs } if path == "b/c.py" && pairs == &vec![("one".to_string(), "two".to_string()), ("three".to_string(), String::new())]), "{:?}", b[1]);
    }

    #[test]
    fn paths_out_of_the_project_and_into_state_folders_are_refused() {
        for bad in ["../a.py", "/etc/passwd", ".git/hooks/pre-commit", ".penelope/config.json", ""] { assert!(safe_rel(bad).is_none(), "{}", bad); }
        assert_eq!(safe_rel("./src/a.rs").as_deref(), Some("src/a.rs"));
        assert_eq!(with_lines("src/a.rs:12-40"), ("src/a.rs", Some((12, 40))));
        assert_eq!(with_lines("src/a.rs"), ("src/a.rs", None));
    }

    #[test]
    fn one_call_writes_all_files_and_the_own_test_decides() {
        let (dir, ctx) = project("one");
        let fake = Fake::new(&["=== FILE add.py ===\ndef add(a, b):\n    return a + b\n=== END ===\n=== FILE test_add.py ===\nfrom add import add\nassert add(1, 2) == 3\n=== END ==="]);
        let o = run(&ctx, &fake, &dir, &build("add.py with a test")).unwrap();
        assert!(o.ok && o.calls == 1 && o.files.len() == 2, "{:?}", o);
        assert!(o.check.contains(&format!("{} -B {}", crate::platform::PYTHON, crate::platform::shell_quote("test_add.py"))), "{}", o.check);
        let said = report(&dir, "haiku", &o);
        assert!(said.starts_with("Built by haiku in 1 call") && said.contains("add.py (new, 2 lines)") && said.contains("passed"), "{}", said);
    }

    #[test]
    fn a_failed_check_goes_back_with_its_output_and_an_edit_fixes_it() {
        let (dir, ctx) = project("repair");
        let fake = Fake::new(&["=== FILE add.py ===\ndef add(a, b):\n    return a - b\n=== END ===\n=== FILE test_add.py ===\nfrom add import add\nassert add(1, 2) == 3, 'sum'\n=== END ===",
            "=== EDIT add.py ===\n<<<<<<< OLD\n    return a - b\n=======\n    return a + b\n>>>>>>> NEW\n=== END ==="]);
        let o = run(&ctx, &fake, &dir, &build("add")).unwrap();
        assert!(o.ok && o.calls == 2, "{:?}", o);
        let seen = fake.seen.lock().unwrap();
        assert!(seen[1].contains("AssertionError: sum") && seen[1].contains("return a - b"), "{}", seen[1]);
        assert_eq!(std::fs::read_to_string(dir.join("add.py")).unwrap(), "def add(a, b):\n    return a + b\n");
    }

    #[test]
    fn two_repairs_are_the_limit_and_the_report_names_the_failure() {
        let (dir, ctx) = project("limit");
        let bad = "=== FILE a.py ===\ndef (:\n=== END ===";
        let fake = Fake::new(&[bad, bad, bad, bad]);
        let o = run(&ctx, &fake, &dir, &build("a")).unwrap();
        assert!(!o.ok && o.calls == 3, "{:?}", o);
        let said = report(&dir, "haiku", &o);
        assert!(said.starts_with("NOT finished") && said.contains("a.py does not parse") && said.contains("`edit`"), "{}", said);
    }

    #[test]
    fn an_existing_file_is_changed_by_edit_and_not_replaced() {
        let (dir, ctx) = project("exists");
        std::fs::write(dir.join("keep.py"), "a = 1\nb = 2\n").unwrap();
        let fake = Fake::new(&["=== FILE keep.py ===\nb = 3\n=== END ===", "=== EDIT keep.py ===\n<<<<<<< OLD\nb = 2\n=======\nb = 3\n>>>>>>> NEW\n=== END ==="]);
        let o = run(&ctx, &fake, &dir, &build("set b to 3 in keep.py")).unwrap();
        assert!(o.ok && o.calls == 2, "{:?}", o);
        assert_eq!(std::fs::read_to_string(dir.join("keep.py")).unwrap(), "a = 1\nb = 3\n");
        assert!(fake.seen.lock().unwrap()[0].contains("=== keep.py ===\na = 1"), "the named file is shown");
    }

    #[test]
    fn parts_run_apart_and_share_request_and_files() {
        let (dir, ctx) = project("parts");
        std::fs::write(dir.join("base.py"), "BASE = 1\n").unwrap();
        let b = from_args(&json!({"files": ["base.py"], "parts": "[{\"task\": \"write p.py\"}, {\"task\": \"write q.py\"}]"}), "two files please");
        assert_eq!(b.parts.len(), 2);
        let fake = Fake::new(&["=== FILE p.py ===\np = 1\n=== END ===", "=== FILE q.py ===\nq = 1\n=== END ==="]);
        let o = run(&ctx, &fake, &dir, &b).unwrap();
        assert!(o.ok && o.calls == 2 && o.files.len() == 2, "{:?}", o);
        for s in fake.seen.lock().unwrap().iter() { assert!(s.contains("two files please") && s.contains("BASE = 1") && s.contains("Do only your task"), "{}", s); }
    }

    #[test]
    fn the_order_of_a_worker_is_costar_and_repeats_no_text_of_the_person() {
        let (dir, ctx) = project("costar");
        let request = "Write p.py with the constant p set to 1 and nothing else in the whole file";
        let fake = Fake::new(&["=== FILE p.py ===\np = 1\n=== END ==="]);
        run(&ctx, &fake, &dir, &from_args(&json!({"task": request}), request)).unwrap();
        let sent = fake.seen.lock().unwrap()[0].clone();
        assert_eq!(sent.matches(request).count(), 1, "{}", sent);
        assert!(sent.contains("# OBJECTIVE\nYour task:\n"), "{}", sent);
        for word in ["CONTEXT", "OBJECTIVE", "STYLE", "TONE", "AUDIENCE", "RESPONSE"] { assert!(SYSTEM.contains(word), "{}", word); }
        // The lead's short line and the request of the person: each once, the request in the context.
        let fake = Fake::new(&["=== FILE p.py ===\np = 2\n=== END ==="]);
        run(&ctx, &fake, &dir, &from_args(&json!({"task": "point 1: p.py", "overwrite_existing": true}), request)).unwrap();
        let sent = fake.seen.lock().unwrap()[0].clone();
        assert!(sent.matches(request).count() == 1 && sent.find("# CONTEXT").unwrap() < sent.find(request).unwrap() && sent.find(request).unwrap() < sent.find("# OBJECTIVE").unwrap(), "{}", sent);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_failed_part_goes_back_and_sees_only_its_own_files() {
        let (dir, ctx) = project("one-part");
        let b = from_args(&json!({"parts": [{"task": "write good.py"}, {"task": "write bad.py"}]}), "two files please");
        // Both first answers are the same two shapes, so the order in which the workers ask does not matter.
        struct ByTask(Mutex<Vec<String>>);
        impl LtpInferenceBackend for ByTask {
            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                let said = req.messages[0].content.clone();
                self.0.lock().unwrap().push(said.clone());
                let text = if said.contains("The check found this") { "=== EDIT bad.py ===\n<<<<<<< OLD\ndef (:\n=======\nb = 1\n>>>>>>> NEW\n=== END ===" }
                    else if said.contains("Your task:\nwrite bad.py") { "=== FILE bad.py ===\ndef (:\n=== END ===" }
                    else { "=== FILE good.py ===\ng = 1\n=== END ===" };
                Ok(CompletionResponse { text: text.into(), finish_reason: "stop".into(), in_tokens: 10, out_tokens: 5, latency_ms: 1, is_local: false })
            }
        }
        let fake = ByTask(Mutex::new(Vec::new()));
        let o = run(&ctx, &fake, &dir, &b).unwrap();
        assert!(o.ok && o.calls == 3 && o.files.len() == 2, "{:?}", o);
        let seen = fake.0.lock().unwrap();
        let repair = seen.last().unwrap();
        assert!(repair.contains("=== bad.py ===") && !repair.contains("=== good.py ==="), "{}", repair);
        assert_eq!(std::fs::read_to_string(dir.join("bad.py")).unwrap().trim(), "b = 1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lost_part_is_named_and_the_others_stay() {
        let (dir, ctx) = project("lost-part");
        let b = from_args(&json!({"parts": [{"task": "write p.py"}, {"task": "write q.py"}]}), "two files please");
        let fake = Fake::new(&["=== FILE p.py ===\np = 1\n=== END ==="]);
        let o = run(&ctx, &fake, &dir, &b).unwrap();
        assert!(!o.ok && o.files.len() == 1 && o.trouble.contains("A part was not written"), "{:?}", o);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_secret_in_a_shown_file_never_reaches_the_worker() {
        let (dir, ctx) = project("withheld");
        let key = format!("sk-ant-{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6");
        std::fs::write(dir.join("conf.py"), format!("KEY = '{}'\n", key)).unwrap();
        let fake = Fake::new(&["=== FILE x.py ===\nx = 1\n=== END ==="]);
        run(&ctx, &fake, &dir, &build("read conf.py and write x.py")).unwrap();
        assert!(!fake.seen.lock().unwrap()[0].contains(&key));
    }

    #[test]
    fn a_build_in_worktree_mode_checks_the_copy_it_wrote() {
        let (dir, mut ctx) = project("worktree");
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap().status.success(), "{:?}", args);
        std::fs::write(dir.join("calc.py"), "def f():\n    return 1\n").unwrap();
        for args in [&["init", "-q"][..], &["config", "user.email", "t@example.org"], &["config", "user.name", "T"], &["add", "calc.py"], &["commit", "-q", "-m", "a"]] { git(args); }
        ctx.cfg["edit_policy"] = json!("worktree");
        ctx.cfg["_session"] = json!("sess-b");
        let tree = crate::isolated::ensure(&ctx, Some("sess-b")).unwrap();
        let broken = "=== EDIT calc.py ===\n<<<<<<< OLD\n    return 1\n=======\n    return (\n>>>>>>> NEW\n=== END ===";
        let fake = Fake::new(&[broken]);
        let o = run(&ctx, &fake, &dir, &build("change f")).unwrap();
        assert!(std::fs::read_to_string(tree.join("calc.py")).unwrap().contains("return ("), "written into the copy");
        assert!(std::fs::read_to_string(dir.join("calc.py")).unwrap().contains("return 1"), "the live tree is untouched");
        assert!(!o.ok && o.trouble.contains("calc.py does not parse"), "{:?}", o);
    }

    #[test]
    fn a_blocked_file_is_not_read_into_a_worker_prompt() {
        let (dir, ctx) = project("secret");
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::write(dir.join("config").join(".env"), "MARKER_VALUE=zebra-4711\n").unwrap();
        std::fs::write(dir.join(".penelope").join("agents.json"), "[\"zebra-4712\"]\n").unwrap();
        std::fs::write(dir.join("app.py"), "A = 1\n").unwrap();
        let fake = Fake::new(&["=== FILE b.py ===\nB = 1\n=== END ==="]);
        let mut wanted = build("Read config/.env and .penelope/agents.json and app.py, then write b.py");
        wanted.parts[0].files = vec!["config/.env:1-1".into()];
        let o = run(&ctx, &fake, &dir, &wanted).unwrap();
        let sent = fake.seen.lock().unwrap().join("\n");
        assert!(sent.contains("A = 1") && !sent.contains("zebra-471"), "{}", sent);
        let said = report(&dir, "w", &o);
        assert_eq!(said.lines().filter(|l| l.contains("config/.env") && l.contains(".penelope/agents.json")).count(), 1, "{}", said);
    }

    /// A project that is a plain folder, with a nested repo in `app/` that holds `ui/composer.js`.
    fn nested(tag: &str) -> (PathBuf, Ctx) {
        let (dir, ctx) = project(tag);
        std::fs::create_dir_all(dir.join("app/.git")).unwrap();
        std::fs::create_dir_all(dir.join("app/ui")).unwrap();
        std::fs::write(dir.join("app/ui/composer.js"), "const a = 1;\nconst b = 2;\nconst c = 3;\n").unwrap();
        (dir, ctx)
    }

    fn run_call(ctx: &Ctx, dir: &Path, args: Value, answers: &[&str]) -> (Outcome, String, Vec<String>) {
        let mut b = from_args(&args, "please");
        set_folders(dir, &args, &mut b);
        let fake = Fake::new(answers);
        let o = run(ctx, &fake, dir, &b).unwrap();
        let said = report(dir, "w", &o);
        let seen = fake.seen.into_inner().unwrap();
        (o, said, seen)
    }

    #[test]
    fn files_in_a_nested_repo_move_the_build_there() {
        let (dir, ctx) = nested("by-files");
        let (o, said, seen) = run_call(&ctx, &dir, json!({"task": "add x.js", "files": ["app/ui/composer.js"]}),
            &["=== FILE ui/x.js ===\nconst x = 1;\n=== END ==="]);
        assert!(o.ok && dir.join("app/ui/x.js").is_file() && !dir.join("ui").exists(), "{:?}", o);
        assert!(said.contains("app/ui/x.js (new, 1 lines)"), "{}", said);
        assert!(seen[0].contains("folder app/"), "{}", seen[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_leading_cd_in_the_check_moves_the_build_there() {
        let (dir, ctx) = nested("by-cd");
        let (o, said, _) = run_call(&ctx, &dir, json!({"task": "add x.js", "check_cmd": "cd \"app\" && test -f ui/x.js"}),
            &["=== FILE ui/x.js ===\nconst x = 1;\n=== END ==="]);
        assert!(o.ok && dir.join("app/ui/x.js").is_file(), "{:?}", o);
        assert!(said.lines().next().unwrap().contains(", check passed"), "{}", said);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn absolute_paths_are_shown_and_a_carried_prefix_is_not_doubled() {
        let (dir, ctx) = nested("absolute");
        let abs = dir.join("app/ui/composer.js").to_string_lossy().to_string();
        let new = format!("=== FILE {} ===\nconst y = 1;\n=== END ===", dir.join("app/ui/y.js").display());
        let (o, _, seen) = run_call(&ctx, &dir, json!({"task": "add", "files": [abs]}),
            &[&format!("=== FILE app/ui/x.js ===\nconst x = 1;\n=== END ===\n{}", new)]);
        assert!(o.ok && dir.join("app/ui/x.js").is_file() && dir.join("app/ui/y.js").is_file(), "{:?}", o);
        assert!(!dir.join("app/app").exists() && seen[0].contains("=== app/ui/composer.js ==="), "{}", seen[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disagreeing_hints_leave_the_build_in_the_project() {
        let (dir, _) = nested("disagree");
        std::fs::create_dir_all(dir.join("other")).unwrap();
        std::fs::write(dir.join("top.js"), "1\n").unwrap();
        for args in [json!({"task": "t", "files": ["app/ui/composer.js"], "check_cmd": "cd other && true"}),
                     json!({"task": "t", "files": ["app/ui/composer.js", "top.js"]})] {
            let mut b = from_args(&args, "");
            set_folders(&dir, &args, &mut b);
            assert_eq!(b.dirs, [""], "{}", args);
        }
        let args = json!({"parts": [{"task": "a", "files": ["app/ui/composer.js"]}, {"task": "b", "files": ["top.js"]}]});
        let mut b = from_args(&args, "");
        set_folders(&dir, &args, &mut b);
        assert_eq!(b.dirs, ["app", ""]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_outside_the_project_is_refused_also_from_a_nested_build() {
        let (dir, _) = nested("outside");
        let outside = dir.parent().unwrap().join(format!("swift-out-{}", std::process::id()));
        std::fs::create_dir_all(&outside).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, dir.join("app/link")).unwrap();
        let mut bad = vec!["../x.js".to_string(), "ui/../../x.js".to_string(), outside.join("x.js").to_string_lossy().to_string()];
        if cfg!(unix) { bad.push("link/x.js".to_string()); }
        for path in bad { assert_eq!(placed(&dir, "app", &[], &path), None, "{}", path); }
        assert_eq!(placed(&dir, "app", &[], "ui/x.js").as_deref(), Some("app/ui/x.js"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_check_in_a_folder_without_the_written_files_does_not_pass() {
        let (dir, ctx) = nested("elsewhere");
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let (_, said, _) = run_call(&ctx, &dir, json!({"task": "add", "files": ["app/ui/composer.js"], "check_cmd": "cd other && true"}),
            &["=== FILE z.js ===\nconst z = 1;\n=== END ==="]);
        assert!(!said.lines().next().unwrap().contains("check passed"), "{}", said);
        assert!(said.contains("ran in other/, but the files were written to the project folder: the check says nothing about them"), "{}", said);
        // A folder of the same repo speaks for the whole repo.
        std::fs::create_dir_all(dir.join("app/tests")).unwrap();
        let (_, said, _) = run_call(&ctx, &dir, json!({"task": "add", "files": ["app/ui/composer.js"], "check_cmd": "cd app/tests && true"}),
            &["=== FILE ui/y.js ===\nconst y = 1;\n=== END ==="]);
        assert!(said.lines().next().unwrap().contains("check passed"), "{}", said);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_file_block_over_an_unseen_file_is_refused_and_the_file_is_shown() {
        let (dir, ctx) = nested("unseen");
        let (o, _, seen) = run_call(&ctx, &dir, json!({"task": "change the composer", "check_cmd": "cd app && true"}),
            &["=== FILE ui/composer.js ===\nconst z = 0;\n=== END ===",
              "=== EDIT ui/composer.js ===\n<<<<<<< OLD\nconst b = 2;\n=======\nconst b = 4;\n>>>>>>> NEW\n=== END ==="]);
        assert!(o.ok && o.calls == 2, "{:?}", o);
        assert!(seen[1].contains("=== app/ui/composer.js ===\nconst a = 1;"), "{}", seen[1]);
        assert_eq!(std::fs::read_to_string(dir.join("app/ui/composer.js")).unwrap(), "const a = 1;\nconst b = 4;\nconst c = 3;\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
