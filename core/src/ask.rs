//! The question dialog: the data of `ask_user` v2, the file protocol to the full screen interface, the state machine
//! of the dialog and the text the model reads back.
//!
//! The model sends 1 to 6 questions. Each has a short header, 2 to 6 options with an optional description, a flag for
//! several answers and a flag that lets the person type a free answer. The old form (`question` plus `options` as
//! plain texts) stays valid and is handled in `tools::ask_user`.
//!
//! The interface names a folder in PENELOPE_APPROVE_DIR. A question set is the file `ID.req` with `"kind":"questions"`,
//! the answer is the file `ID.ans`. The dialog itself (`Dialog`) holds no drawing code, so its keys are tested without
//! a terminal and the same state machine can run in another front end.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds the dialog waits for the person when `ask.timeout_secs` is not set.
pub const DEFAULT_TIMEOUT: u64 = 900;
pub const MAX_QUESTIONS: usize = 6;
const MAX_OPTIONS: usize = 6;

#[derive(Clone, Debug, PartialEq)]
pub struct Opt {
    pub label: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub question: String,
    pub header: String,
    pub options: Vec<Opt>,
    pub multi_select: bool,
    pub allow_text: bool,
    /// An optional diff or detail text shown with the question (uniform approval protocol).
    pub diff: String,
    /// The working folder the question is about; frontends may show it.
    pub cwd: String,
    /// The question asks for a user name and a password. A front end shows two fields and writes them into the vault;
    /// neither the model, the answer nor a file of the dialog ever holds them.
    pub login: Option<Login>,
}

/// The page a login question is about.
#[derive(Clone, Debug, PartialEq)]
pub struct Login {
    pub url: String,
    /// The vault already holds a login for this host.
    pub stored: bool,
    /// The Blob that asks. The answer lets it use this login; empty for the chat itself.
    pub agent: String,
}

impl Question {
    /// The question for a front end without a login card. The text comes from the model and may name another page, so the
    /// address the yes counts for stands under it.
    pub fn shown(&self) -> String {
        match &self.login {
            Some(l) if l.agent.is_empty() => format!("{}\nLogin for {}", self.question, l.url),
            Some(l) => format!("{}\nLogin for {}, used by {}", self.question, l.url, l.agent),
            None => self.question.clone(),
        }
    }
}

/// The answers of a login question.
pub const LOGIN_DONE: &str = "Im Tresor gespeichert";
pub const LOGIN_USE: &str = "Zugang benutzen";
pub const LOGIN_NO: &str = "Nicht jetzt";

impl Question {
    /// A plain question without detail text or folder.
    pub fn plain(question: String, header: String, options: Vec<Opt>, multi_select: bool, allow_text: bool) -> Question {
        Question { question, header, options, multi_select, allow_text, diff: String::new(), cwd: String::new(), login: None }
    }
    /// A yes/no approval with the uniform Once/Session/Always/Deny choices, plus
    /// the folder and the detail text every frontend shows the same way.
    pub fn approval(question: &str, cwd: &str, diff: &str) -> Question {
        Question {
            question: short(question, 4000),
            header: "Approval".to_string(),
            options: vec![
                Opt { label: "Once".to_string(), description: "allow this once".to_string() },
                Opt { label: "Session".to_string(), description: "allow for this session".to_string() },
                Opt { label: "Always".to_string(), description: "remember for this project".to_string() },
                Opt { label: "Deny".to_string(), description: "do not do it".to_string() },
            ],
            multi_select: false,
            allow_text: false,
            diff: short(diff, 4000),
            cwd: short(cwd, 500),
            login: None,
        }
    }
}

/// The answer to one question: chosen labels, a typed text, or closed.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Answer {
    pub labels: Vec<String>,
    pub text: Option<String>,
    pub closed: bool,
}

impl Answer {
    pub fn closed() -> Answer {
        Answer { labels: Vec::new(), text: None, closed: true }
    }
    #[cfg(test)]
    pub fn chosen(label: &str) -> Answer {
        Answer { labels: vec![label.to_string()], text: None, closed: false }
    }
    #[cfg(test)]
    pub fn typed(text: &str) -> Answer {
        Answer { labels: Vec::new(), text: Some(text.to_string()), closed: false }
    }
    /// The answer as one line: labels joined, then the typed text.
    pub fn line(&self) -> String {
        if self.closed {
            return "closed".to_string();
        }
        let mut parts: Vec<String> = Vec::new();
        if !self.labels.is_empty() {
            parts.push(self.labels.join(", "));
        }
        if let Some(t) = self.text.as_ref().filter(|t| !t.trim().is_empty()) {
            parts.push(format!("typed: {}", t.trim()));
        }
        if parts.is_empty() { "closed".to_string() } else { parts.join(" + ") }
    }
    fn to_value(&self) -> Value {
        json!({"labels": self.labels, "text": self.text, "closed": self.closed})
    }
    fn from_value(v: &Value) -> Answer {
        Answer {
            labels: v["labels"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
            text: v["text"].as_str().map(String::from),
            closed: v["closed"].as_bool().unwrap_or(false),
        }
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Seconds the person has: `ask.timeout_secs` from the configuration, 10 to 86400, default 900.
pub fn timeout_secs(ctx: &Ctx) -> u64 {
    ctx.cfg["ask"]["timeout_secs"].as_u64().unwrap_or(DEFAULT_TIMEOUT).clamp(10, 86_400)
}

fn short(text: &str, n: usize) -> String {
    text.trim().chars().take(n).collect()
}

fn parse_option(v: &Value) -> Option<Opt> {
    match v {
        Value::String(s) => Some(Opt { label: short(s, 70), description: String::new() }),
        Value::Object(_) => Some(Opt { label: short(v["label"].as_str().unwrap_or(""), 70), description: short(v["description"].as_str().unwrap_or(""), 160) }),
        _ => None,
    }
}

/// Reads the `questions` list of an `ask_user` call (or of a request file). Every fault names the question and the rule.
pub fn parse_questions(v: &Value) -> Result<Vec<Question>, String> {
    let parsed_string;
    let target = if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.starts_with('[') {
            if let Ok(arr @ Value::Array(_)) = serde_json::from_str::<Value>(trimmed) {
                parsed_string = arr;
                &parsed_string
            } else {
                v
            }
        } else {
            v
        }
    } else {
        v
    };
    let list = target.as_array().ok_or("questions must be a list of 1 to 6 questions")?;
    if list.is_empty() || list.len() > MAX_QUESTIONS {
        return Err(format!("give 1 to {} questions, got {}", MAX_QUESTIONS, list.len()));
    }
    let mut out = Vec::new();
    for (i, q) in list.iter().enumerate() {
        let n = i + 1;
        let question = short(q["question"].as_str().unwrap_or(""), MAX_TEXT);
        if question.is_empty() {
            return Err(format!("question {} has no text", n));
        }
        let login = match login_of(&q["login"]) {
            Ok(login) => login,
            Err(e) => return Err(format!("question {}: {}", n, e)),
        };
        if let Some(login) = login {
            let yes = if login.stored { LOGIN_USE } else { LOGIN_DONE };
            out.push(Question {
                question,
                header: "Login".to_string(),
                options: [yes, LOGIN_NO].iter().map(|l| Opt { label: l.to_string(), description: String::new() }).collect(),
                multi_select: false,
                allow_text: false,
                diff: String::new(),
                cwd: String::new(),
                login: Some(login),
            });
            continue;
        }
        let options: Vec<Opt> = q["options"].as_array().map(|a| a.iter().filter_map(parse_option).collect()).unwrap_or_default();
        // No option at all is an open question: the person types the answer. One option alone is no choice.
        let open = q["options"].as_array().is_none_or(Vec::is_empty);
        if !open && (options.len() < 2 || options.len() > MAX_OPTIONS || options.iter().any(|o| o.label.is_empty())) {
            return Err(format!("question {} needs 2 to {} options, each with a label", n, MAX_OPTIONS));
        }
        let mut labels: Vec<&String> = options.iter().map(|o| &o.label).collect();
        labels.sort();
        labels.dedup();
        if labels.len() != options.len() {
            return Err(format!("question {} repeats an option label", n));
        }
        let header = short(q["header"].as_str().unwrap_or(""), 16);
        out.push(Question {
            question,
            header: if header.is_empty() { format!("Q{}", n) } else { header },
            options,
            multi_select: !open && q["multi_select"].as_bool().unwrap_or(false),
            allow_text: open || q["allow_text"].as_bool().unwrap_or(true),
            // twice the question: the text moved out of a question plus the details of the model itself
            diff: short(q["diff"].as_str().unwrap_or(""), 2 * MAX_TEXT + 2),
            cwd: short(q["cwd"].as_str().unwrap_or(""), 500),
            login: None,
        });
    }
    Ok(out)
}

/// `login` of a question: the address of the page as text (from a model) or the object of a request file.
fn login_of(v: &Value) -> Result<Option<Login>, String> {
    let url = v.as_str().or_else(|| v["url"].as_str()).unwrap_or("").trim();
    if url.is_empty() { return Ok(None); }
    let url = crate::vault::login_address(url)?;
    Ok(Some(Login { url, stored: v["stored"].as_bool().unwrap_or(false), agent: short(v["agent"].as_str().unwrap_or(""), 80) }))
}

/// True for a question that wants a password typed into an open answer: "Wie lautet dein Passwort?". A question about
/// a password field with choices ("Soll das Passwortfeld größer sein?") is none.
fn wants_secret(q: &Question) -> bool {
    const SECRET: [&str; 12] = ["passwort", "password", "kennwort", "passphrase", "zugangsdaten", "anmeldedaten", "login-daten", "logindaten",
        "credentials", "login data", "contraseña", "api-key"];
    const YOUR: [&str; 9] = ["dein", "ihr", "your", "tu ", "su ", "gib ", "nenne", "enter ", "wie lautet"];
    let text = q.question.to_lowercase();
    q.allow_text && q.login.is_none() && SECRET.iter().any(|w| text.contains(w)) && YOUR.iter().any(|w| text.contains(w))
}

/// The longest question text that is read, in characters.
const MAX_TEXT: usize = 4000;

/// A question longer than this is cut down to the sentences that ask.
const PLAIN_QUESTION: usize = 120;

/// The questions of a model. The person reads one plain sentence per question; what a model wrote around it moves to
/// the details, which every front end shows smaller or closed. A request file is read with `parse_questions`, so an
/// approval always shows its whole text.
pub fn from_model(v: &Value) -> Result<Vec<Question>, String> {
    let qs = parse_questions(v)?;
    if qs.iter().any(wants_secret) {
        return Err("Never ask for a password or a login as text. Ask one question with `login` set to the address of the sign-in page: the person types it into the vault and you get vault: references.".to_string());
    }
    Ok(qs.into_iter().map(|mut q| { q.diff = short(&q.diff, MAX_TEXT); one_sentence(q) }).collect())
}

/// Keeps the sentences that ask as the question and puts the rest into `diff`. A question of fewer than four words
/// ("Continue?") keeps the sentence before it, because that one says what it is about. A short question, and a text
/// without a question mark, stay as they are.
pub fn one_sentence(mut q: Question) -> Question {
    let text = q.question.trim().to_string();
    if text.chars().count() <= PLAIN_QUESTION && !text.contains('\n') {
        return q;
    }
    let list: Vec<&str> = sentences(&text).into_iter().map(|(a, b)| &text[a..b]).collect();
    let mut keep: Vec<bool> = list.iter().map(|s| s.trim_end().trim_end_matches(CLOSERS).ends_with(['?', '？', '؟'])).collect();
    let Some(first) = keep.iter().position(|k| *k) else { return q };
    let words: usize = list.iter().zip(&keep).filter(|(_, k)| **k)
        .map(|(s, _)| s.split_whitespace().count() + s.chars().filter(|c| *c >= '\u{3040}').count() / 2).sum();       // Chinese and Japanese have no spaces
    if words < 4 {
        if let Some(before) = (0..first).rev().find(|i| !list[*i].trim().is_empty() && !is_item(list[*i])) {
            keep[before] = true;
        }
    }
    let asked = list.iter().zip(&keep).filter(|(_, k)| **k).map(|(s, _)| s.trim()).collect::<Vec<_>>().join(" ");
    let mut rest = String::new();
    for (i, s) in list.iter().enumerate().filter(|(i, _)| !keep[*i]) {
        let after_a_gap = i > 0 && keep[i - 1];
        if after_a_gap && !rest.is_empty() && !rest.ends_with('\n') {
            rest.push('\n');
        }
        rest.push_str(if after_a_gap { s.strip_prefix([' ', '\n']).unwrap_or(s) } else { s });
    }
    let rest = rest.trim_matches('\n').trim_end().to_string();
    if !rest.is_empty() {
        q.question = asked;
        q.diff = if q.diff.is_empty() { rest } else { format!("{}\n\n{}", rest, q.diff) };
    }
    q
}

/// Marks that may stand between the end of a sentence and the space after it: `**Which one?** `.
const CLOSERS: [char; 11] = ['*', '_', '`', ')', ']', '"', '\'', '»', '“', '”', '’'];

/// Words with a period that end no sentence, three letters or more. A capital letter may follow in German.
const SHORT_WORDS: [&str; 22] = ["inkl", "exkl", "bzw", "ggf", "etc", "usw", "evtl", "vgl", "bspw", "sog", "max", "min", "abs", "art", "prof",
    "incl", "approx", "resp", "zzgl", "abzgl", "ing", "dipl"];

/// A line of a list: `- a`, `* a`, `• a`, `1. a`, `2) a`.
fn is_item(line: &str) -> bool {
    let line = line.trim_start();
    let after = line.trim_start_matches(|c: char| c.is_ascii_digit());
    line.starts_with("- ") || line.starts_with("* ") || line.starts_with("• ") || (after.len() < line.len() && (after.starts_with(". ") || after.starts_with(") ")))
}

/// The byte ranges of the sentences of a text, without a gap between them. A line end closes a sentence only after a
/// mark, before an empty line and around a line of a list, because a model also breaks a line inside a sentence. A
/// period closes one only after a word of three letters or more that is no abbreviation, and before no small letter.
fn sentences(text: &str) -> Vec<(usize, usize)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let end_of = |k: usize| chars.get(k + 1).map(|(i, _)| *i).unwrap_or(text.len());
    let mut out = Vec::new();
    let (mut from, mut word, mut k) = (0, String::new(), 0);
    while k < chars.len() {
        let c = chars[k].1;
        let mut end = false;
        if c == '\n' {
            let (before, after) = (text[from..chars[k].0].trim_end(), &text[end_of(k)..]);
            let next = after.split('\n').next().unwrap_or("");
            let line = before.rsplit('\n').next().unwrap_or("");
            end = before.is_empty() || before.trim_end_matches(CLOSERS).ends_with(['.', '?', '!', ':', '。', '？', '！']) || next.trim().is_empty() || is_item(next) || is_item(line);
        } else if matches!(c, '？' | '！' | '。' | '؟') {
            end = true;
        } else if matches!(c, '?' | '!' | '.') {
            let mut last = k;
            while chars.get(last + 1).is_some_and(|(_, n)| CLOSERS.contains(n)) {
                last += 1;
            }
            let after = &text[end_of(last)..];
            end = after.is_empty() || after.starts_with(char::is_whitespace);
            if c == '.' {
                end = end && word.chars().count() >= 3 && !SHORT_WORDS.contains(&word.to_lowercase().as_str())
                    && !after.trim_start().starts_with(char::is_lowercase);
            }
            if end {
                k = last;
            }
        }
        if end {
            out.push((from, end_of(k)));
            from = end_of(k);
        }
        if chars[k].1.is_alphanumeric() { word.push(chars[k].1) } else { word.clear() }
        k += 1;
    }
    if from < text.len() {
        out.push((from, text.len()));
    }
    out
}

pub fn questions_to_value(qs: &[Question]) -> Value {
    Value::Array(qs.iter().map(|q| json!({
        "question": q.question, "header": q.header, "multi_select": q.multi_select, "allow_text": q.allow_text,
        "diff": q.diff, "cwd": q.cwd,
        "login": q.login.as_ref().map(|l| json!({"url": l.url, "stored": l.stored, "agent": l.agent})),
        "options": q.options.iter().map(|o| json!({"label": o.label, "description": o.description})).collect::<Vec<_>>()
    })).collect())
}

/// Appends one approval line to `.penelope/approvals.jsonl`: time, question, folder,
/// answer and source. Every frontend shares this file, so the audit is one place.
pub fn audit(ctx: &Ctx, question: &str, cwd: &str, answer: &str, source: &str) {
    audit_at(&ctx.root, question, cwd, answer, source);
}

/// The same audit without a context: the project root is the nearest ancestor of
/// `cwd` (or the current folder) that holds a `.penelope` folder.
pub fn audit_at(start: &std::path::Path, question: &str, cwd: &str, answer: &str, source: &str) {
    let mut root = if start.is_absolute() { start.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(start) };
    loop {
        if root.join(".penelope").is_dir() { break; }
        match root.parent() {
            Some(p) if p != root => root = p.to_path_buf(),
            _ => break,
        }
    }
    let line = json!({"t": now_secs(), "question": short(question, 300), "cwd": short(cwd, 300),
        "answer": short(answer, 30), "source": short(source, 30)});
    let path = root.join(".penelope/approvals.jsonl");
    let mut text = serde_json::to_string(&line).unwrap_or_default();
    text.push('\n');
    if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
    if let Ok(old) = std::fs::read_to_string(&path) {
        // Keep the audit small: the last 500 lines stay.
        let keep: Vec<&str> = old.lines().rev().take(499).collect();
        let mut trimmed = keep.into_iter().rev().collect::<Vec<_>>().join("\n");
        if !trimmed.is_empty() { trimmed.push('\n'); }
        let _ = std::fs::write(&path, format!("{}{}", trimmed, text));
    } else {
        let _ = std::fs::write(&path, text);
    }
}

/// How a question set ended.
#[derive(Debug, PartialEq)]
pub enum Reply {
    Answers(Vec<Answer>),
    Closed,
    TimedOut(u64),
    /// No interface can show the questions.
    Nobody,
    /// The front end could not show a dialog and gave the model a text to act on.
    Text(String),
}

/// The folder of the question files. The ACP server names its own in PENELOPE_ASK_DIR; the full screen interface uses
/// the approval folder.
pub fn dir() -> Option<std::path::PathBuf> {
    ["PENELOPE_ASK_DIR", "PENELOPE_APPROVE_DIR"].iter().find_map(|k| std::env::var(k).ok().filter(|d| !d.trim().is_empty())).map(Into::into)
}

/// True when someone can answer.
pub fn available() -> bool {
    dir().is_some()
}

/// Set by the plain front ends (`penelope ask`, `chat --plain`) when stdin and stderr are a terminal and no dialog
/// folder exists. The MCP child of the claude command inherits it through the server environment and asks on
/// /dev/tty, because its own stdin is the protocol pipe.
pub const TERMINAL_ENV: &str = "PENELOPE_TERMINAL";

/// True when a person sits at a terminal: stdin and stderr are terminals, or a parent that had one said so.
pub fn terminal_here() -> bool {
    if own_terminal() {
        return true;
    }
    std::env::var(TERMINAL_ENV).map(|v| v == "1").unwrap_or(false) && tty_open().is_some()
}

/// True when stdin and stderr of this process are terminals. The answer is read once and kept: `penelope acp` primes it
/// before its first blocking read of stdin. On Windows the terminal check on a pipe queries the handle, and that query
/// waits for a read that another thread has pending on the same handle, so a tool call of an ACP turn hung there.
pub fn own_terminal() -> bool {
    use std::io::IsTerminal;
    static OWN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OWN.get_or_init(|| std::io::stdin().is_terminal() && std::io::stderr().is_terminal())
}

/// Marks this process as one with a terminal for the MCP child it starts. Does nothing without a terminal or when a
/// dialog folder exists.
pub fn mark_terminal() {
    if dir().is_none() && own_terminal() {
        std::env::set_var(TERMINAL_ENV, "1");
    }
}

#[cfg(unix)]
fn tty_open() -> Option<(std::fs::File, std::fs::File)> {
    let read = std::fs::OpenOptions::new().read(true).open("/dev/tty").ok()?;
    let write = std::fs::OpenOptions::new().write(true).open("/dev/tty").ok()?;
    Some((read, write))
}

#[cfg(windows)]
fn tty_open() -> Option<(std::fs::File, std::fs::File)> {
    let read = std::fs::OpenOptions::new().read(true).open("CONIN$").ok()?;
    let write = std::fs::OpenOptions::new().write(true).open("CONOUT$").ok()?;
    Some((read, write))
}

#[cfg(not(any(unix, windows)))]
fn tty_open() -> Option<(std::fs::File, std::fs::File)> {
    None
}

/// The plain y/N question on the real terminal: stdin and stderr when this process has them, else /dev/tty.
pub fn ask_terminal(qs: &[Question]) -> Reply {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        let stdin = std::io::stdin();
        return ask_terminal_in(&mut stdin.lock(), &mut std::io::stderr(), qs);
    }
    match tty_open() {
        Some((read, mut write)) => ask_terminal_in(&mut std::io::BufReader::new(read), &mut write, qs),
        None => Reply::Nobody,
    }
}

/// One y/N question on a terminal, default No. It shows the text of the dialog, then asks for the first option after
/// "No" (`[y/N]`). `y` or `yes` picks that option; anything else, an empty line and end of input pick the first option.
/// Only the first question is asked: a confirm dialog has one.
pub fn ask_terminal_in(input: &mut dyn std::io::BufRead, out: &mut dyn std::io::Write, qs: &[Question]) -> Reply {
    let Some(q) = qs.first().filter(|q| q.options.len() >= 2) else { return Reply::Nobody };
    let _ = writeln!(out, "\n{}", q.shown());
    let _ = write!(out, "{}? [y/N] ", q.options[1].label);
    let _ = out.flush();
    let mut line = String::new();
    let yes = input.read_line(&mut line).map(|n| n > 0).unwrap_or(false)
        && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    let label = if yes { q.options[1].label.clone() } else { q.options[0].label.clone() };
    Reply::Answers(vec![Answer { labels: vec![label], text: None, closed: false }])
}

/// Where a confirm question of the main turn goes.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Where {
    Dialog,
    Terminal,
    Nowhere,
}

/// The dialog folder first, then a terminal, else nowhere. A turn that is not the main one never asks.
pub fn where_to_ask(main_turn: bool, dialog: bool, terminal: bool) -> Where {
    match (main_turn, dialog, terminal) {
        (false, _, _) => Where::Nowhere,
        (true, true, _) => Where::Dialog,
        (true, false, true) => Where::Terminal,
        _ => Where::Nowhere,
    }
}

/// The confirm question of this process: the answer function, or None when nobody can answer.
pub fn confirm_here(ctx: &Ctx) -> Option<Box<dyn Fn(&[Question]) -> Reply>> {
    let main = main_turn_here() || ctx.cfg["_ask_person"].as_bool() == Some(true);
    match where_to_ask(main, available(), terminal_here()) {
        Where::Dialog => {
            let timeout = timeout_secs(ctx);
            Some(Box::new(move |qs| ask_confirm(qs, timeout)))
        }
        Where::Terminal => Some(Box::new(ask_terminal)),
        Where::Nowhere => None,
    }
}

/// Puts the questions of the model to the person and waits at most `timeout` seconds.
pub fn ask_questions(qs: &[Question], timeout: u64) -> Reply {
    match dir() {
        Some(dir) => ask_in(&dir, qs, timeout, false),
        None => Reply::Nobody,
    }
}

/// The final yes of Penelope itself ("Create this cluster?"). Only this call may look like an approval in an editor.
pub fn ask_confirm(qs: &[Question], timeout: u64) -> Reply {
    match dir() {
        Some(dir) => ask_in(&dir, qs, timeout, true),
        None => Reply::Nobody,
    }
}

thread_local! {
    static SESSION: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Runs a block as the turn of one ACP session, so a question it asks reaches the editor in that session.
pub fn with_session<T>(id: &str, f: impl FnOnce() -> T) -> T {
    let before = SESSION.with(|s| s.replace(id.to_string()));
    let out = f();
    SESSION.with(|s| *s.borrow_mut() = before);
    out
}

/// The ACP session of this turn: set on this thread, or inherited by an MCP child as PENELOPE_ACP_SESSION.
pub fn current_session() -> String {
    let own = SESSION.with(|s| s.borrow().clone());
    if own.is_empty() { std::env::var("PENELOPE_ACP_SESSION").unwrap_or_default() } else { own }
}

thread_local! {
    static ORIGIN: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Names the run a request comes from, for an interface that runs several sessions in one process. A thread-local on
/// the turn thread; an MCP child gets it in this variable. Every request file carries it as `origin`.
pub const ORIGIN_ENV: &str = "PENELOPE_ORIGIN";

/// Runs a block as the run `id`.
pub fn with_origin<T>(id: &str, f: impl FnOnce() -> T) -> T {
    let before = ORIGIN.with(|s| s.replace(id.to_string()));
    let out = f();
    ORIGIN.with(|s| *s.borrow_mut() = before);
    out
}

/// The run set on this thread. A helper thread takes it over with `adopt_origin`.
pub fn thread_origin() -> String {
    ORIGIN.with(|s| s.borrow().clone())
}

pub fn adopt_origin(id: String) {
    ORIGIN.with(|s| *s.borrow_mut() = id);
}

/// The run of this request: set on this thread, or inherited by an MCP child. Empty when the interface names none.
pub fn origin() -> String {
    let own = thread_origin();
    if own.is_empty() { std::env::var(ORIGIN_ENV).unwrap_or_default() } else { own }
}

/// Set for the MCP child of a Blob turn that the person started in Penelope Desktop: that turn may ask like the main chat.
pub const PERSON_ENV: &str = "PENELOPE_PERSON_TURN";

/// True for the interactive main turn. A scout, a part of a cluster and a subagent inherit the question folder but
/// must not put a dialog in front of the person.
pub fn is_main_turn(scout: bool, cluster: Option<&str>, role: &str) -> bool {
    !scout && cluster.map(|c| c.trim().is_empty()).unwrap_or(true) && role.trim().is_empty()
}

/// `is_main_turn` for this process.
pub fn main_turn_here() -> bool {
    let person = std::env::var(PERSON_ENV).map(|v| v == "1").unwrap_or(false);
    if person && !crate::scout::inside() && crate::clusters::current_cluster().map(|c| c.trim().is_empty()).unwrap_or(true) {
        return true;
    }
    is_main_turn(crate::scout::inside(), crate::clusters::current_cluster().as_deref(), &std::env::var("PENELOPE_ROLE").unwrap_or_default())
}

/// The file protocol against one folder. The loop checks every 200 ms for the answer file.
pub fn ask_in(dir: &Path, qs: &[Question], timeout: u64, confirm: bool) -> Reply {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let id = format!("{}-{}", std::process::id(), nanos);
    let (req, ans, tmp) = (dir.join(format!("{}.req", id)), dir.join(format!("{}.ans", id)), dir.join(format!("{}.tmp", id)));
    let body = json!({"kind": "questions", "command": qs.first().map(|q| q.shown()).unwrap_or_default(), "cwd": "",
                      "questions": questions_to_value(qs), "deadline": now_secs() + timeout, "timeout": timeout,
                      "confirm": confirm, "session": current_session(), "origin": origin()});
    if fs::write(&tmp, body.to_string()).is_err() || fs::rename(&tmp, &req).is_err() {
        return Reply::Nobody;
    }
    let started = std::time::Instant::now();
    loop {
        if let Ok(answer) = fs::read_to_string(&ans) {
            let _ = fs::remove_file(&ans);
            let _ = fs::remove_file(&req);
            return parse_reply(&answer, qs.len());
        }
        if crate::modes::current_cancel().map(|c| c.load(std::sync::atomic::Ordering::SeqCst)).unwrap_or(false) {
            let _ = fs::remove_file(&req);
            let _ = fs::remove_file(&ans);
            return Reply::Closed;
        }
        if started.elapsed().as_secs() >= timeout {
            let _ = fs::remove_file(&req);
            let _ = fs::remove_file(&ans);          // an answer that came in the same moment is late
            return Reply::TimedOut(timeout);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// True if a process with this id runs. Linux reads `/proc`, other Unix systems send signal 0, Windows opens the process
/// and reads its exit code. A process of another user that cannot be inspected counts as alive. 0 is no process of ours:
/// for `kill` it means the own process group and would always succeed.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        win::alive(pid)
    }
    #[cfg(target_os = "linux")]
    {
        Path::new("/proc").join(pid.to_string()).exists()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        std::process::Command::new("kill").args(["-0", &pid.to_string()]).stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(true)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
        true
    }
}

/// When the process started, as a number that only compares for equality with the same call later: clock ticks since
/// boot on Linux (`/proc/PID/stat`, field 22), the creation time on Windows. None where it cannot be read. A marker
/// file stores it next to the process id, so a new process that got the same id is not taken for the old one.
pub fn pid_start(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        start_from_stat(&fs::read_to_string(Path::new("/proc").join(pid.to_string()).join("stat")).ok()?)
    }
    #[cfg(windows)]
    {
        win::start(pid)
    }
    #[cfg(target_os = "macos")]
    {
        // `struct proc_bsdinfo` of <sys/proc_info.h>: 136 bytes, the start time (seconds, microseconds) fills the last 16.
        extern "C" {
            fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut std::ffi::c_void, size: i32) -> i32;
        }
        const PROC_PIDTBSDINFO: i32 = 3;
        let mut info = [0u64; 17];
        // SAFETY: the buffer is 136 bytes, aligned to 8, and the call writes at most `size` bytes.
        let n = unsafe { proc_pidinfo(pid as i32, PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), 136) };
        (n == 136).then(|| info[15] * 1_000_000 + info[16])
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = pid;
        None
    }
}

/// Field 22 of a `/proc/PID/stat` line. The command name in field 2 may hold spaces and parentheses, so the fields are
/// counted from the last `)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn start_from_stat(stat: &str) -> Option<u64> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

/// True when the process `pid` runs and, if the marker stored a start, is the process that wrote the marker. A start
/// that cannot be read now (or was not stored) leaves the process id alone to decide.
pub fn same_process(pid: u32, start: Option<u64>) -> bool {
    pid_alive(pid) && match (start, pid_start(pid)) {
        (Some(stored), Some(now)) => stored == now,
        _ => true,
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
        fn GetProcessTimes(handle: *mut c_void, creation: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
    }

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: i32 = 5;

    pub fn alive(pid: u32) -> bool {
        // SAFETY: plain calls of the Win32 API with a handle that this function opens and closes.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                // The process exists but belongs to someone else; any other error means there is no such process.
                return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED);
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok == 0 || code == STILL_ACTIVE
        }
    }

    pub fn start(pid: u32) -> Option<u64> {
        // SAFETY: as above; the four FILETIME structs live for the call.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let (mut created, mut exited, mut kernel, mut user) = (FileTime::default(), FileTime::default(), FileTime::default(), FileTime::default());
            let ok = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user);
            CloseHandle(handle);
            (ok != 0).then(|| ((created.high as u64) << 32) | created.low as u64)
        }
    }
}

/// Removes the files of requests nobody waits for: the asking process is gone, or the deadline of a question set passed.
pub fn drop_stale(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let id = name.rsplit_once('.').map(|(a, _)| a).unwrap_or(&name);
        let pid: Option<u32> = id.split_once('-').and_then(|(p, _)| p.parse().ok());        // ids are PID-NANOS
        let mut stale = pid.map(|p| !pid_alive(p)).unwrap_or(false);
        if name.ends_with(".req") && !stale {
            let v: Value = fs::read_to_string(e.path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
            stale = v["deadline"].as_u64().map(|d| d > 0 && d < now_secs()).unwrap_or(false);
        }
        if stale {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// The answer file: JSON with `answers`, or anything else (an empty file) for a closed dialog.
pub fn parse_reply(text: &str, n: usize) -> Reply {
    let Ok(v) = serde_json::from_str::<Value>(text.trim()) else { return Reply::Closed };
    if let Some(t) = v["text_fallback"].as_str() {
        return Reply::Text(t.to_string());
    }
    let Some(list) = v["answers"].as_array() else { return Reply::Closed };
    let mut answers: Vec<Answer> = list.iter().map(Answer::from_value).collect();
    answers.resize(n, Answer::closed());
    if answers.iter().all(|a| a.closed) { Reply::Closed } else { Reply::Answers(answers) }
}

pub fn answers_file(answers: &[Answer]) -> String {
    json!({"answers": answers.iter().map(Answer::to_value).collect::<Vec<_>>()}).to_string()
}

/// One line per question for the transcript and for the model.
pub fn answer_lines(qs: &[Question], answers: &[Answer]) -> Vec<String> {
    qs.iter().zip(answers).enumerate().map(|(i, (q, a))| format!("{}. {}: {} -> {}", i + 1, q.header, q.question, a.line())).collect()
}

/// What the model reads after the dialog ended.
pub fn reply_text(qs: &[Question], reply: &Reply) -> String {
    let careful = "Go on with the option marked (Recommended), or the most careful choice when none is marked, and say which one you took.";
    match reply {
        Reply::Answers(a) => format!("the user answered {} question{}:\n{}", qs.len(), if qs.len() == 1 { "" } else { "s" }, answer_lines(qs, a).join("\n")),
        Reply::Closed => format!("the user closed the dialog without an answer. {}", careful),
        Reply::TimedOut(s) => format!("the user did not answer within {} seconds. {}", s, careful),
        Reply::Nobody => format!("nobody can answer outside the full screen interface. {}", careful),
        Reply::Text(t) => t.clone(),
    }
}

/// One key of the dialog, without a terminal crate. Each frontend maps its own key event to this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Esc,
    Tab,
    BackTab,
    Left,
    Right,
    Up,
    Down,
    Enter,
    Backspace,
    PageUp,
    PageDown,
    Char(char),
    /// A key the dialog does not use.
    Other,
}

/// What a person sees as the state of the dialog.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Continue,
    Send(Vec<Answer>),
    Close,
}

#[derive(Clone, Debug)]
pub struct Dialog {
    pub qs: Vec<Question>,
    /// The open question. `qs.len()` is the summary page.
    pub tab: usize,
    pub cursor: Vec<usize>,
    pub picked: Vec<Vec<bool>>,
    pub text: Vec<String>,
    pub typing: bool,
    /// Unix seconds at which the asker gives up.
    pub deadline: u64,
    pub warn: String,
    /// First visible row of a long question text.
    pub scroll: usize,
}

impl Dialog {
    pub fn new(qs: Vec<Question>, deadline: u64) -> Dialog {
        let n = qs.len();
        let picked = qs.iter().map(|q| vec![false; q.options.len()]).collect();
        Dialog { qs, tab: 0, cursor: vec![0; n], picked, text: vec![String::new(); n], typing: false, deadline, warn: String::new(), scroll: 0 }
    }

    /// Builds the dialog from a request file written by `ask_in`.
    pub fn from_request(v: &Value) -> Option<Dialog> {
        let qs = parse_questions(&v["questions"]).ok()?;
        Some(Dialog::new(qs, v["deadline"].as_u64().unwrap_or(0)))
    }

    pub fn remaining(&self, now: u64) -> u64 {
        self.deadline.saturating_sub(now)
    }

    pub fn on_summary(&self) -> bool {
        self.tab >= self.qs.len()
    }

    /// The options plus, when allowed, the row for a typed answer.
    pub fn rows(&self, i: usize) -> usize {
        self.qs[i].options.len() + usize::from(self.qs[i].allow_text)
    }

    pub fn answered(&self, i: usize) -> bool {
        self.picked[i].iter().any(|p| *p) || !self.text[i].trim().is_empty()
    }

    pub fn answers(&self) -> Vec<Answer> {
        self.qs.iter().enumerate().map(|(i, q)| {
            let labels = q.options.iter().zip(&self.picked[i]).filter(|(_, p)| **p).map(|(o, _)| o.label.clone()).collect();
            let t = self.text[i].trim();
            Answer { labels, text: if t.is_empty() { None } else { Some(t.to_string()) }, closed: false }
        }).collect()
    }

    fn pick(&mut self, i: usize, k: usize) {
        if self.qs[i].multi_select {
            self.picked[i][k] = !self.picked[i][k];
        } else {
            self.picked[i].iter_mut().for_each(|p| *p = false);
            self.picked[i][k] = true;
            self.text[i].clear();
        }
        self.cursor[i] = k;
    }

    fn go(&mut self, tab: usize) {
        self.tab = tab.min(self.qs.len());
        self.scroll = 0;
        self.typing = false;
        self.warn.clear();
    }

    /// One key. Esc always closes the whole dialog.
    pub fn key(&mut self, code: Key) -> Outcome {
        if code == Key::Other {
            return Outcome::Continue;
        }
        if code == Key::Esc {
            return Outcome::Close;
        }
        match code {
            Key::PageDown => { self.scroll += 3; return Outcome::Continue; }
            Key::PageUp => { self.scroll = self.scroll.saturating_sub(3); return Outcome::Continue; }
            _ => {}
        }
        if self.on_summary() {
            match code {
                Key::Enter => match (0..self.qs.len()).find(|i| !self.answered(*i)) {
                    None => return Outcome::Send(self.answers()),
                    Some(i) => {
                        self.go(i);
                        self.warn = format!("question {} has no answer yet", i + 1);
                    }
                },
                Key::Left | Key::BackTab | Key::Up => self.go(self.tab.saturating_sub(1)),
                _ => {}
            }
            return Outcome::Continue;
        }
        let i = self.tab;
        let n_opts = self.qs[i].options.len();
        let text_row = self.qs[i].allow_text.then_some(n_opts);
        match code {
            Key::Tab => { self.go(self.tab + 1); return Outcome::Continue; }
            Key::BackTab => { self.go(self.tab.saturating_sub(1)); return Outcome::Continue; }
            _ => {}
        }
        if self.typing {
            match code {
                Key::Char(c) => { self.text[i].push(c); if !self.qs[i].multi_select { self.picked[i].iter_mut().for_each(|p| *p = false); } }
                Key::Backspace => { self.text[i].pop(); }
                Key::Enter => {
                    self.typing = false;
                    if self.text[i].trim().is_empty() {
                        self.warn = "type an answer or choose one of the options".to_string();
                    } else {
                        self.go(self.tab + 1);
                    }
                }
                Key::Up => { self.typing = false; self.cursor[i] = n_opts.saturating_sub(1); }
                Key::Down => self.typing = false,
                _ => {}
            }
            return Outcome::Continue;
        }
        self.warn.clear();
        match code {
            Key::Up => self.cursor[i] = self.cursor[i].saturating_sub(1),
            Key::Down => self.cursor[i] = (self.cursor[i] + 1).min(self.rows(i) - 1),
            Key::Right => self.go(self.tab + 1),
            Key::Left => self.go(self.tab.saturating_sub(1)),
            Key::Char(c) if c.is_ascii_digit() && c != '0' && (c as usize - '0' as usize) <= n_opts && Some(self.cursor[i]) != text_row => {
                let k = c as usize - '1' as usize;
                self.pick(i, k);
                if !self.qs[i].multi_select { self.go(self.tab + 1); }
            }
            Key::Char(' ') => {
                if Some(self.cursor[i]) == text_row { self.typing = true; } else { let k = self.cursor[i]; self.pick(i, k); }
            }
            Key::Enter => {
                if Some(self.cursor[i]) == text_row {
                    self.typing = true;
                } else if self.qs[i].multi_select {
                    if self.answered(i) {
                        self.go(self.tab + 1);
                    } else {
                        self.warn = "choose at least one with space".to_string();
                    }
                } else {
                    let k = self.cursor[i];
                    self.pick(i, k);
                    self.go(self.tab + 1);
                }
            }
            Key::Char(c) if text_row.is_some() && !c.is_control() => {
                // A letter starts the free answer.
                self.cursor[i] = n_opts;
                self.typing = true;
                self.text[i].push(c);
                if !self.qs[i].multi_select { self.picked[i].iter_mut().for_each(|p| *p = false); }
            }
            _ => {}
        }
        Outcome::Continue
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_login_question_names_the_page_and_no_question_asks_for_a_password_as_text() {
        let qs = from_model(&json!([{"question": "Wie meldest du dich an?", "login": "https://example.org/login?next=secret#x"}])).unwrap();
        let login = qs[0].login.clone().unwrap();
        assert_eq!((login.url.as_str(), login.stored, qs[0].allow_text), ("https://example.org/login", false, false));
        assert_eq!(qs[0].options[0].label, LOGIN_DONE);
        // The request file carries it to the window and back.
        let mut sent = qs.clone();
        sent[0].login = Some(Login { stored: true, agent: "builder".into(), ..login });
        let back = parse_questions(&questions_to_value(&sent)).unwrap();
        assert_eq!(back[0].login, sent[0].login);
        assert_eq!(sent[0].shown(), "Wie meldest du dich an?\nLogin for https://example.org/login, used by builder");
        assert_eq!(back[0].options[0].label, LOGIN_USE);
        for bad in ["http://example.org", "https://me:pw@example.org/", "file:///etc/passwd", "example"] {
            assert!(from_model(&json!([{"question": "Login?", "login": bad}])).is_err(), "{}", bad);
        }

        let open = |q: &str| from_model(&json!([{"question": q, "options": ["a", "b"]}]));
        for q in ["Wie lautet dein Passwort?", "Please enter your password.", "Nenne mir deine Zugangsdaten."] {
            assert!(open(q).unwrap_err().contains("login"), "{}", q);
        }
        assert!(open("Soll das Passwortfeld größer sein?").is_ok());
        assert!(from_model(&json!([{"question": "Hast du dein Passwort geändert?", "options": ["Ja", "Nein"], "allow_text": false}])).is_ok());
    }

    #[test]
    fn a_dead_process_is_not_alive_and_a_new_process_under_an_old_id_is_not_the_old_one() {
        let me = std::process::id();
        assert!(pid_alive(me), "this process runs");
        assert!(!pid_alive(4_000_000_000), "no process has this id: on Windows too, where OpenProcess says so");
        assert!(same_process(me, None), "a marker without a start leaves the id alone to decide");
        assert!(!same_process(4_000_000_000, None));
        let start = pid_start(me);
        if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
            assert!(start.is_some(), "the start of this process can be read");
            assert_eq!(pid_start(me), start, "it does not change");
            assert!(same_process(me, start));
            assert!(!same_process(me, start.map(|s| s + 1)), "the id is the same, the start is not: another process");
            assert_eq!(pid_start(4_000_000_000), None);
        } else {
            assert!(same_process(me, Some(1)), "where the start cannot be read, the id decides");
        }
    }

    #[test]
    fn the_start_is_field_22_of_the_stat_line_whatever_the_command_name_holds() {
        let line = "1234 (my (odd) name) S 1 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 100 18446744073709551615 0 0 0";
        assert_eq!(start_from_stat(line), Some(987654));
        assert_eq!(start_from_stat("1 (a) S 1"), None);
        assert_eq!(start_from_stat("no parenthesis"), None);
    }

    use super::*;

    fn q(n: usize, multi: bool, text: bool) -> Value {
        json!({"question": format!("Which {}?", n), "header": format!("H{}", n), "multi_select": multi, "allow_text": text,
               "options": [{"label": "alpha", "description": "first"}, "beta", {"label": "gamma"}]})
    }

    fn dialog(multi: bool) -> Dialog {
        Dialog::new(parse_questions(&json!([q(1, multi, true), q(2, false, false)])).unwrap(), now_secs() + 100)
    }

    #[test]
    fn the_schema_takes_one_to_six_questions_with_two_to_six_options() {
        assert_eq!(parse_questions(&json!([q(1, false, true)])).unwrap().len(), 1);
        assert!(parse_questions(&json!([])).unwrap_err().contains("1 to 6"));
        assert!(parse_questions(&json!((0..7).map(|i| q(i, false, true)).collect::<Vec<_>>())).unwrap_err().contains("1 to 6"));
        assert!(parse_questions(&json!([{"question": "x", "options": ["only"]}])).unwrap_err().contains("2 to 6 options"));
        assert!(parse_questions(&json!([{"question": "x", "options": ["a", "b", "c", "d", "e", "f", "g"]}])).unwrap_err().contains("2 to 6 options"));
        assert!(parse_questions(&json!([{"question": "", "options": ["a", "b"]}])).unwrap_err().contains("no text"));
        let open = parse_questions(&json!([{"question": "Which address?", "allow_text": false, "multi_select": true}])).unwrap().remove(0);
        assert!(open.options.is_empty() && open.allow_text && !open.multi_select, "a question without options is answered with words");
        assert!(from_model(&json!([{"question": "Wie lautet dein Passwort?"}])).unwrap_err().contains("login"), "an open question asks for no password");
        assert!(parse_questions(&json!([{"question": "x", "options": ["a", "a"]}])).unwrap_err().contains("repeats"));
        assert!(parse_questions(&json!({"question": "x"})).is_err());
    }

    #[test]
    fn defaults_fill_the_header_and_allow_text_and_options_may_be_texts_or_objects() {
        let qs = parse_questions(&json!([{"question": "Pick", "options": ["a", {"label": "b", "description": "why"}]}])).unwrap();
        assert_eq!(qs[0].header, "Q1");
        assert!(qs[0].allow_text && !qs[0].multi_select);
        assert_eq!(qs[0].options[1], Opt { label: "b".into(), description: "why".into() });
        let long = parse_questions(&json!([{"question": "x", "header": "a very long header indeed", "options": ["a", "b"]}])).unwrap();
        assert_eq!(long[0].header.chars().count(), 16);
    }

    #[test]
    fn a_single_choice_advances_and_the_summary_sends() {
        let mut d = dialog(false);
        assert_eq!(d.key(Key::Char('2')), Outcome::Continue);
        assert_eq!(d.tab, 1);
        assert_eq!(d.key(Key::Down), Outcome::Continue);
        assert_eq!(d.key(Key::Enter), Outcome::Continue);
        assert!(d.on_summary());
        match d.key(Key::Enter) {
            Outcome::Send(a) => assert_eq!(a, vec![Answer::chosen("beta"), Answer::chosen("beta")]),
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn multi_select_toggles_with_space_and_needs_one_pick() {
        let mut d = dialog(true);
        d.key(Key::Enter);
        assert_eq!(d.tab, 0, "nothing picked yet");
        assert!(d.warn.contains("at least one"));
        d.key(Key::Char(' '));
        d.key(Key::Down);
        d.key(Key::Down);
        d.key(Key::Char(' '));
        d.key(Key::Char('1'));
        assert_eq!(d.answers()[0].labels, vec!["gamma"]);
        d.key(Key::Char('1'));
        d.key(Key::Enter);
        assert_eq!(d.tab, 1);
        assert_eq!(d.answers()[0].labels, vec!["alpha", "gamma"]);
    }

    #[test]
    fn a_free_text_answer_replaces_the_choice_and_enter_confirms_it() {
        let mut d = dialog(false);
        d.key(Key::Char('1'));
        d.key(Key::Left);
        assert!(d.answers()[0].labels == vec!["alpha"]);
        d.key(Key::Down);
        d.key(Key::Down);
        d.key(Key::Down);
        d.key(Key::Enter);
        assert!(d.typing);
        for c in "two weeks".chars() { d.key(Key::Char(c)); }
        d.key(Key::Backspace);
        d.key(Key::Char('s'));
        assert_eq!(d.key(Key::Enter), Outcome::Continue);
        assert_eq!(d.tab, 1);
        let a = d.answers();
        assert_eq!(a[0], Answer::typed("two weeks"));
    }

    #[test]
    fn a_letter_starts_the_free_answer_and_a_question_without_text_row_ignores_it() {
        let mut d = dialog(false);
        d.key(Key::Char('x'));
        assert!(d.typing && d.text[0] == "x");
        d.key(Key::Enter);
        d.go(1);
        d.key(Key::Char('x'));
        assert!(!d.typing && d.text[1].is_empty());
    }

    #[test]
    fn the_summary_refuses_an_unanswered_question_and_jumps_to_it() {
        let mut d = dialog(false);
        d.key(Key::Char('1'));
        d.key(Key::Tab);
        assert!(d.on_summary());
        assert_eq!(d.key(Key::Enter), Outcome::Continue);
        assert_eq!(d.tab, 1);
        assert!(d.warn.contains("question 2"));
    }

    #[test]
    fn escape_closes_the_whole_dialog_anywhere() {
        let mut d = dialog(false);
        assert_eq!(d.key(Key::Esc), Outcome::Close);
        d.key(Key::Char('x'));
        assert_eq!(d.key(Key::Esc), Outcome::Close);
        d.go(2);
        assert_eq!(d.key(Key::Esc), Outcome::Close);
    }

    #[test]
    fn digits_type_once_the_text_row_is_active_and_still_choose_on_an_option_row() {
        let mut d = Dialog::new(parse_questions(&json!([q(1, false, true)])).unwrap(), now_secs() + 100);
        for _ in 0..3 { d.key(Key::Down); }
        assert_eq!(d.cursor[0], 3);
        d.key(Key::Char('2'));
        assert!(d.typing && d.text[0] == "2", "a digit on the text row starts the free answer");
        for c in "0 days".chars() { d.key(Key::Char(c)); }
        assert_eq!(d.text[0], "20 days");
        d.key(Key::Enter);
        assert_eq!(d.answers()[0], Answer::typed("20 days"));
        let mut e = Dialog::new(parse_questions(&json!([q(1, false, true)])).unwrap(), now_secs() + 100);
        e.key(Key::Char('2'));
        assert_eq!(e.answers()[0], Answer::chosen("beta"), "on an option row a digit still chooses");
    }

    #[test]
    fn stale_request_files_are_dropped() {
        let dir = std::env::temp_dir().join(format!("penelope-stale-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        let live = format!("{{\"deadline\": {}}}", now_secs() + 600);
        let past = format!("{{\"deadline\": {}}}", now_secs() - 5);
        fs::write(dir.join(format!("{}-1.req", me)), live).unwrap();
        fs::write(dir.join(format!("{}-2.req", me)), past).unwrap();
        fs::write(dir.join("x.req"), "{}").unwrap();
        #[cfg(target_os = "linux")]
        fs::write(dir.join("4294967294-1.req"), "{}").unwrap();
        drop_stale(&dir);
        assert!(dir.join(format!("{}-1.req", me)).exists(), "a live asker with time left stays");
        assert!(!dir.join(format!("{}-2.req", me)).exists(), "a deadline in the past goes");
        assert!(dir.join("x.req").exists(), "a request without a process id is left alone");
        #[cfg(target_os = "linux")]
        assert!(!dir.join("4294967294-1.req").exists(), "a dead process goes");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_long_question_text_scrolls_and_the_page_keys_never_answer() {
        let mut d = dialog(false);
        d.key(Key::PageDown);
        assert_eq!(d.scroll, 3);
        d.key(Key::PageUp);
        d.key(Key::PageUp);
        assert_eq!(d.scroll, 0);
        assert!(!d.answered(0));
    }

    #[test]
    fn the_timeout_comes_from_the_configuration_and_defaults_to_900_seconds() {
        let mut ctx = Ctx { root: std::env::temp_dir(), cfg: json!({}) };
        assert_eq!(timeout_secs(&ctx), 900);
        ctx.cfg = json!({"ask": {"timeout_secs": 120}});
        assert_eq!(timeout_secs(&ctx), 120);
        ctx.cfg = json!({"ask": {"timeout_secs": 1}});
        assert_eq!(timeout_secs(&ctx), 10);
        let d = Dialog::new(parse_questions(&json!([q(1, false, true)])).unwrap(), 1000);
        assert_eq!(d.remaining(940), 60);
        assert_eq!(d.remaining(2000), 0);
    }

    #[test]
    fn the_file_protocol_times_out_and_returns_answers() {
        let dir = std::env::temp_dir().join(format!("penelope-ask-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let qs = parse_questions(&json!([q(1, false, true)])).unwrap();
        assert_eq!(ask_in(&dir, &qs, 1, false), Reply::TimedOut(1));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "the request file is removed");
        let d2 = dir.clone();
        let helper = std::thread::spawn(move || {
            for _ in 0..50 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                for e in fs::read_dir(&d2).unwrap().flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if let Some(id) = name.strip_suffix(".req") {
                        let body: Value = serde_json::from_str(&fs::read_to_string(e.path()).unwrap()).unwrap();
                        assert_eq!(body["kind"], "questions");
                        assert!(body["deadline"].as_u64().unwrap() > now_secs());
                        // Renamed into place: an empty answer file means a closed dialog, so a half written one must not be seen.
                        let tmp = d2.join(format!("{}.part", id));
                        fs::write(&tmp, answers_file(&[Answer::chosen("beta")])).unwrap();
                        fs::rename(&tmp, d2.join(format!("{}.ans", id))).unwrap();
                        return;
                    }
                }
            }
        });
        assert_eq!(ask_in(&dir, &qs, 30, false), Reply::Answers(vec![Answer::chosen("beta")]));
        helper.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replies_read_back_as_text_with_closed_and_typed_answers() {
        let qs = parse_questions(&json!([q(1, true, true), q(2, false, true)])).unwrap();
        let a = vec![Answer { labels: vec!["alpha".into(), "beta".into()], text: Some("and more".into()), closed: false }, Answer::closed()];
        let text = reply_text(&qs, &Reply::Answers(a));
        assert!(text.contains("1. H1: Which 1? -> alpha, beta + typed: and more"), "{}", text);
        assert!(text.contains("2. H2: Which 2? -> closed"), "{}", text);
        assert!(reply_text(&qs, &Reply::Closed).contains("closed the dialog"));
        assert!(reply_text(&qs, &Reply::TimedOut(900)).contains("within 900 seconds"));
        assert_eq!(parse_reply("", 2), Reply::Closed);
        assert_eq!(parse_reply("{\"answers\":[{\"labels\":[\"a\"],\"closed\":false}]}", 2), Reply::Answers(vec![Answer::chosen("a"), Answer::closed()]));
    }

    #[test]
    fn the_terminal_question_defaults_to_no() {
        let q = Question::plain("Install x?".to_string(), "Plugin".to_string(),
            vec![Opt { label: "No".to_string(), description: String::new() }, Opt { label: "Install, tools denied".to_string(), description: String::new() }], false, false);
        for (typed, label) in [("y\n", "Install, tools denied"), ("YES\n", "Install, tools denied"), ("\n", "No"), ("n\n", "No"), ("", "No"), ("yeah\n", "No")] {
            let mut out: Vec<u8> = Vec::new();
            let reply = ask_terminal_in(&mut std::io::Cursor::new(typed.as_bytes().to_vec()), &mut out, std::slice::from_ref(&q));
            assert_eq!(reply, Reply::Answers(vec![Answer::chosen(label)]), "{:?}", typed);
            let shown = String::from_utf8(out).unwrap();
            assert!(shown.contains("Install x?") && shown.ends_with("Install, tools denied? [y/N] "), "{:?}", shown);
        }
        assert_eq!(ask_terminal_in(&mut std::io::Cursor::new(Vec::new()), &mut Vec::new(), &[]), Reply::Nobody);
    }

    #[test]
    fn parse_questions_accepts_json_encoded_array_and_rejects_plain_string() {
        let raw = json!([q(1, false, true)]).to_string();
        let parsed = parse_questions(&Value::String(raw)).expect("JSON-encoded array should parse");
        assert_eq!(parsed.len(), 1);
        assert!(parse_questions(&Value::String("Which?".to_string())).is_err());
    }

    #[test]
    fn approval_carries_diff_and_cwd_and_the_audit_is_one_file() {
        let q = Question::approval("run make?", "/tmp/proj", "diff --git a");
        assert_eq!((q.header.as_str(), q.cwd.as_str(), q.diff.as_str()), ("Approval", "/tmp/proj", "diff --git a"));
        assert_eq!(q.options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(),
            vec!["Once", "Session", "Always", "Deny"]);
        let v = questions_to_value(std::slice::from_ref(&q));
        assert_eq!((v[0]["diff"].as_str(), v[0]["cwd"].as_str()), (Some("diff --git a"), Some("/tmp/proj")));
        let back = parse_questions(&v).unwrap();
        assert_eq!((back[0].diff.as_str(), back[0].cwd.as_str()), ("diff --git a", "/tmp/proj"));
        let dir = std::env::temp_dir().join(format!("penelope-ask-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        audit(&ctx, "run make?", "/tmp/proj", "yes", "dialog");
        audit(&ctx, "run make?", "/tmp/proj", "no", "terminal");
        let text = std::fs::read_to_string(dir.join(".penelope/approvals.jsonl")).unwrap();
        assert!(text.lines().count() == 2 && text.contains("\"answer\":\"yes\"") && text.contains("\"source\":\"terminal\""), "{}", text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_request_names_its_run_and_two_runs_do_not_share_it() {
        let dir = std::env::temp_dir().join(format!("penelope-origin-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let q = Question::approval("run it?", "", "");
        let hs: Vec<_> = ["desk-one", "desk-two"].iter().map(|run| {
            let (dir, q, run) = (dir.clone(), q.clone(), run.to_string());
            std::thread::spawn(move || with_origin(&run, || ask_in(&dir, &[q], 1, false)))
        }).collect();
        std::thread::sleep(std::time::Duration::from_millis(400));
        let mut seen: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("req"))
            .map(|e| serde_json::from_str::<Value>(&std::fs::read_to_string(e.path()).unwrap()).unwrap()["origin"].as_str().unwrap_or("").to_string()).collect();
        seen.sort();
        assert_eq!(seen, ["desk-one", "desk-two"]);
        for h in hs { let _ = h.join(); }
        let one = with_origin("desk-one", crate::checker::session);
        assert_ne!(one, with_origin("desk-two", crate::checker::session));
        assert_eq!(thread_origin(), "", "the run ends with its block");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_person_reads_one_sentence_and_the_rest_becomes_details() {
        let ask = |text: &str| from_model(&json!([{"question": text, "options": ["a", "b"]}])).unwrap().remove(0);
        let long = ask("Ich habe mir das Projekt angesehen, z. B. den Ordner src, und dort liegen zwei Ansätze nebeneinander. Welche Datenbank soll das Projekt nutzen? SQLite braucht keinen Server, Postgres schon.");
        assert_eq!(long.question, "Welche Datenbank soll das Projekt nutzen?");
        assert!(long.diff.starts_with("Ich habe mir das Projekt angesehen, z. B. den Ordner src") && long.diff.ends_with("SQLite braucht keinen Server, Postgres schon."), "{}", long.diff);
        let lines = ask("Stand:\n- Version 1.2 ist fertig\n\nSoll ich sie veröffentlichen?");
        assert_eq!((lines.question.as_str(), lines.diff.as_str()), ("Soll ich sie veröffentlichen?", "Stand:\n- Version 1.2 ist fertig"));
        // a line broken inside the sentence, an abbreviation, a mark in bold and a list stay whole
        let broken = "Should I delete the old orders table\nand rebuild it from last week's dump?";
        assert_eq!((ask(broken).question.as_str(), ask(broken).diff.as_str()), (broken, ""));
        let short = "Soll ich für die Tabellen inkl. der alten Daten und ggf. Kopien der Bilder aus dem Archiv eine ganz neue Datei im Projekt anlegen?";
        assert_eq!((ask(short).question.as_str(), ask(short).diff.as_str()), (short, ""));
        let bold = ask("**Which database?** SQLite needs no server.\nShould old files move over (all of them?) Yes is slow.");
        assert_eq!((bold.question.as_str(), bold.diff.as_str()), ("**Which database?** Should old files move over (all of them?)", "SQLite needs no server.\nYes is slow."));
        let list = ask("Two ways:\n1. SQLite\n2. Postgres\nWhich one?\n```\nif x:\n    y()\n```");
        assert_eq!((list.question.as_str(), list.diff.as_str()), ("Two ways: Which one?", "1. SQLite\n2. Postgres\n```\nif x:\n    y()\n```"));
        assert_eq!(ask(&format!("{}要使用哪个数据库？", "项目里已经有一个草稿。".repeat(14))).question, "要使用哪个数据库？");
        // nothing gets lost: every letter is in the question or in the details
        for text in ["A b c d. E? F g.\n\n- h?\n- i\nJ k l m n o?", "Öäü ß? „Wirklich?“ sagt sie.\n\n\nUnd z. B. das? x", "?\n?\n.", "a?b https://x.test/?q=1 and more words here to go. Ok?"] {
            let long = format!("{}\n{}", text, "Und noch ein Satz mehr hier. ".repeat(5));
            let q = ask(&long);
            let letters = |s: &str| { let mut l: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect(); l.sort_unstable(); l };
            assert_eq!(letters(&format!("{}{}", q.question, q.diff)), letters(&long), "{:?}", q);
        }
        // the details of the model survive the request file next to a long text
        let full = from_model(&json!([{"question": format!("Which one of these two?\n{}", "word ".repeat(790)), "options": ["a", "b"], "diff": format!("{}END", "x".repeat(3900))}])).unwrap();
        assert!(parse_questions(&questions_to_value(&full)).unwrap()[0].diff.ends_with("END"));
        // short, or nothing in it asks: unchanged
        for text in ["Which database? SQLite is enough.", "Pick one"] {
            assert_eq!((ask(text).question.as_str(), ask(text).diff.as_str()), (text, ""));
        }
        let plain = "Nenne die Farbe ".repeat(12);
        assert_eq!((ask(&plain).question.as_str(), ask(&plain).diff.as_str()), (plain.trim(), ""));
        // the details of the model itself stay behind the moved text, and "Go on?" keeps the sentence it is about
        let both = from_model(&json!([{"question": format!("{}This deletes the old table. Go on?", "Background sentence here. ".repeat(6)), "options": ["a", "b"], "diff": "+ line"}])).unwrap().remove(0);
        assert!(both.question == "This deletes the old table. Go on?" && both.diff.starts_with("Background") && both.diff.ends_with("\n\n+ line"), "{:?}", both);
        // two sentences that ask both stay
        let two = ask("Which database should the project use? The first draft had a file for each customer, and that got slow with many customers. Should old files move over?");
        assert_eq!(two.question, "Which database should the project use? Should old files move over?");
        assert_eq!(two.diff, "The first draft had a file for each customer, and that got slow with many customers.");
        // a request file is never cut: an approval shows everything
        let file = parse_questions(&questions_to_value(&[Question::approval("Run rm -r build? It deletes 12 files.\nReally?", "/tmp", "")])).unwrap();
        assert_eq!(file[0].question, "Run rm -r build? It deletes 12 files.\nReally?");
    }

}
