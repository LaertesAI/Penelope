//! The worth-it rule: when a skill is written, and when an existing one is patched.
//!
//! A skill costs index space in every turn, so only three signals create one. The signal is written into the front
//! matter (`signal`, `signal_detail`, `sessions`, `created`, `project`, `topic`) and shown by `penelope skills why`:
//!
//! 1. `language`: a language or framework that the project had not used before (by file extension or a framework word
//!    in the tool calls), in a turn with at least 3 working calls. "Before" is the state at the start of the session:
//!    `seen` holds what the project folder held then.
//! 2. `accepted`: at least 4 turns of one session on the same files or the same topic, then a short positive reply
//!    ("passt", "perfekt", "gefällt mir", "that's it"). The skill holds the requests in order and the steps.
//! 3. `repeat`: the same request for the third time (`repeats.rs`), in a turn with at least 3 working calls.
//!
//! Nothing else creates a skill. The name is `<topic>-<project>`, for example `ui-creation-laertes`.
//!
//! When a turn matches an existing skill again (score at the load threshold of `skilluse.rs`), the skill is patched:
//! the working calls that its body does not hold yet are added under a dated heading and the change log says why. A
//! locked skill is never patched. State lives in `.penelope/skills/.work.json`: the seen set and the turns of the
//! current session, as words and call lines, 160 characters of each request at most.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

/// Turns on one topic before an acceptance counts as the end of an iteration.
pub const MIN_ITERATION: usize = 4;
/// Working calls a turn needs to teach anything.
const MIN_CALLS: usize = 3;
const KEEP_TURNS: usize = 30;

const LANGUAGES: &[(&str, &str)] = &[("rs", "rust"), ("py", "python"), ("ts", "typescript"), ("tsx", "typescript"), ("js", "javascript"), ("jsx", "javascript"),
    ("go", "go"), ("java", "java"), ("kt", "kotlin"), ("swift", "swift"), ("rb", "ruby"), ("php", "php"), ("c", "c"), ("cpp", "cpp"), ("cc", "cpp"),
    ("cs", "csharp"), ("lua", "lua"), ("dart", "dart"), ("sh", "shell"), ("sql", "sql"), ("svelte", "svelte"), ("vue", "vue"), ("zig", "zig"),
    ("ex", "elixir"), ("exs", "elixir"), ("hs", "haskell"), ("scala", "scala")];
const FRAMEWORKS: &[&str] = &["react", "django", "flask", "fastapi", "tailwind", "flutter", "tauri", "electron", "rails", "express", "nextjs", "angular", "svelte", "vue"];
const SKIP_DIRS: &[&str] = &["target", "node_modules", ".git", ".penelope", "vendor", "build", "dist", ".venv", "__pycache__"];

fn path(ctx: &Ctx) -> PathBuf {
    crate::skills::dir(ctx).join(".work.json")
}

fn load(ctx: &Ctx) -> Value {
    fs::read_to_string(path(ctx)).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).filter(|v| v.is_object()).unwrap_or_else(|| json!({}))
}

/// Writes through a temporary file and a rename, so a reader never sees half a file.
fn save(ctx: &Ctx, v: &Value) {
    let _ = fs::create_dir_all(crate::skills::dir(ctx));
    let _ = crate::fslock::write_atomic(&path(ctx), serde_json::to_string(v).unwrap_or_default().as_bytes());
}

/// The lock of the work file. Two sessions of one project read, change and write it one after the other.
fn lock(ctx: &Ctx) -> Option<crate::fslock::Lock> {
    let dir = crate::skills::dir(ctx);
    fs::create_dir_all(&dir).ok()?;
    crate::fslock::Lock::take(&dir, ".work.lock").ok()
}

/// The folder name of the project, as a skill name part.
pub fn project_name(ctx: &Ctx) -> String {
    let raw = ctx.root.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let s = crate::skills::slug(&raw.replace(['_', '.'], " "));
    if s.len() < 2 { "project".to_string() } else { s }
}

fn tool_words(detail: &str) -> Vec<String> {
    detail.split(|c: char| c.is_whitespace() || "\"'(){}[]<>=:;,|`".contains(c)).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// The languages and frameworks that the calls of a turn touch: by file extension and by framework word.
pub fn languages_in(trace: &[crate::tools::Call]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, detail, _, _) in trace {
        for w in tool_words(detail) {
            let lower = w.to_lowercase();
            if let Some((stem, ext)) = lower.rsplit_once('.') {
                if !stem.is_empty() {
                    if let Some((_, lang)) = LANGUAGES.iter().find(|(e, _)| *e == ext) {
                        if !out.iter().any(|o| o == lang) { out.push(lang.to_string()); }
                    }
                }
            }
            if FRAMEWORKS.contains(&lower.as_str()) && !out.contains(&lower) {
                out.push(lower);
            }
        }
    }
    out
}

fn walk(dir: &std::path::Path, depth: usize, budget: &mut usize, out: &mut BTreeSet<String>) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for e in read.flatten() {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if p.is_dir() {
            if depth < 3 && !SKIP_DIRS.contains(&name.as_str()) {
                walk(&p, depth + 1, budget, out);
            }
        } else if let Some((_, ext)) = name.to_lowercase().rsplit_once('.') {
            if let Some((_, lang)) = LANGUAGES.iter().find(|(e, _)| *e == ext) {
                out.insert(lang.to_string());
            }
        }
    }
}

/// What the project folder holds now: languages by extension (3 levels, 3,000 entries) and frameworks named in the
/// manifest files at the top.
pub fn project_languages(ctx: &Ctx) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Some(root) = ctx.root.parent() else { return out };
    let mut budget = 3000;
    walk(root, 0, &mut budget, &mut out);
    for manifest in ["package.json", "Cargo.toml", "pyproject.toml", "requirements.txt", "pubspec.yaml", "Gemfile"] {
        if let Ok(text) = fs::read_to_string(root.join(manifest)) {
            for w in text.chars().take(65_536).collect::<String>().to_lowercase().split(|c: char| !c.is_alphanumeric()) {
                if FRAMEWORKS.contains(&w) { out.insert(w.to_string()); }
            }
        }
    }
    out
}

/// Marks what the project holds at the start of a session as seen. A language that comes later in the session is new.
pub fn seed_seen(ctx: &Ctx) {
    let _lock = lock(ctx);
    let mut state = load(ctx);
    let mut seen: BTreeSet<String> = state["seen"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    seen.extend(project_languages(ctx));
    state["seen"] = json!(seen);
    save(ctx, &state);
}

/// True for a short positive reply that ends a round of changes. A negation anywhere voids it.
pub fn is_acceptance(text: &str) -> bool {
    let t = text.to_lowercase().replace('’', "'");
    if t.split_whitespace().count() > 12 {
        return false;
    }
    let no = [" nicht", "nicht ", "kein ", " not ", "n't", "noch nicht", "aber"];
    if no.iter().any(|n| t.contains(n)) || t.starts_with("not ") {
        return false;
    }
    ["passt", "perfekt", "gefällt mir", "gefaellt mir", "that's it", "thats it", "looks good", "perfect", "genau so", "sieht gut aus", "so ist es gut", "gut so", "ship it", "approved", "love it"]
        .iter().any(|p| t.contains(p))
}

fn files_in(trace: &[crate::tools::Call]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (tool, detail, _, _) in trace {
        if !["write", "edit", "read"].contains(&tool.as_str()) && !detail.contains('/') {
            continue;
        }
        for w in tool_words(detail) {
            if (w.contains('/') || w.rsplit_once('.').map(|(s, e)| !s.is_empty() && e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric())).unwrap_or(false)) && w.len() < 120 && !out.contains(&w) {
                out.push(w);
            }
        }
    }
    out.truncate(12);
    out
}

fn step_lines(ctx: &Ctx, trace: &[crate::tools::Call], max: usize) -> Vec<String> {
    trace.iter().filter(|c| !crate::tools::in_trouble(c))
        .map(|(tool, detail, _, _)| crate::tools::guard(ctx, &format!("`{}` — {}", tool, detail.chars().take(200).collect::<String>()))).take(max).collect()
}

fn word_set(text: &str) -> BTreeSet<String> {
    crate::skilluse::tokens(text).into_iter().collect()
}

/// The largest group of turns that share files or words, as indices. A turn joins when it shares a file with the
/// anchor or at least 30 percent of its words.
fn best_group(turns: &[Value]) -> Vec<usize> {
    let sets: Vec<(BTreeSet<String>, BTreeSet<String>)> = turns.iter().map(|t| {
        let words = t["w"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let files = t["files"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        (words, files)
    }).collect();
    let mut best: Vec<usize> = Vec::new();
    for i in 0..sets.len() {
        let group: Vec<usize> = (0..sets.len()).filter(|&j| j == i || sets[i].1.intersection(&sets[j].1).next().is_some() || crate::skilluse::overlap(&sets[i].0, &sets[j].0) >= 0.3).collect();
        if group.len() > best.len() {
            best = group;
        }
    }
    // the group must reach into the last two turns: the acceptance follows the iteration
    if best.iter().any(|&i| i + 2 >= turns.len()) { best } else { Vec::new() }
}

fn topic_of(turns: &[&Value]) -> String {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for t in turns {
        for w in t["w"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
            match counts.iter_mut().find(|(k, _)| k == w) {
                Some(c) => c.1 += 1,
                None => counts.push((w.to_string(), 1)),
            }
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts.into_iter().filter(|(w, _)| w.chars().all(|c| c.is_ascii_alphabetic()) && w.len() >= 2).take(2).map(|(w, _)| w).collect::<Vec<_>>().join(" ")
}

fn name_of(topic: &str, project: &str) -> String {
    let t = topic.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).take(4).collect::<Vec<_>>().join("-");
    let t = if t.is_empty() { "work".to_string() } else { t };
    let mut name = format!("{}-{}", t, project);
    name.truncate(48);
    name.trim_end_matches('-').to_string()
}

/// Adds the working calls that the body does not hold yet. A locked skill and a turn with nothing new change nothing.
/// Returns how many steps were added.
pub fn patch(ctx: &Ctx, name: &str, steps: &[String], why: &str) -> usize {
    if crate::skillcare::locked(ctx, name) {
        return 0;
    }
    let file = crate::skills::dir(ctx).join(name).join("SKILL.md");
    let Ok(text) = fs::read_to_string(&file) else { return 0 };
    let fresh: Vec<&String> = steps.iter().filter(|s| {
        let key = s.splitn(2, " — ").nth(1).unwrap_or(s).trim();
        !key.is_empty() && !text.contains(key)
    }).take(8).collect();
    if fresh.is_empty() {
        return 0;
    }
    let mut add = format!("\n\n## Added {}\n\n", crate::sessions::stamp(crate::skillcare::now()).chars().take(10).collect::<String>());
    for s in &fresh {
        add.push_str(&format!("- {}\n", s));
    }
    if text.len() + add.len() > 20_000 {
        return 0;
    }
    if fs::write(&file, format!("{}{}", text.trim_end(), add)).is_err() {
        return 0;
    }
    crate::skillcare::log_change(ctx, name, &format!("merged {} new step{}", fresh.len(), if fresh.len() == 1 { "" } else { "s" }), why);
    fresh.len()
}

struct Draft {
    name: String,
    description: String,
    body: String,
    signal: &'static str,
    detail: String,
    topic: String,
    steps: Vec<String>,
}

fn create(ctx: &Ctx, d: Draft, session: &str) -> Option<String> {
    let project = project_name(ctx);
    let meta = [("project", project.clone()), ("topic", d.topic.clone()), ("signal", d.signal.to_string()), ("signal_detail", d.detail.clone()),
                ("sessions", session.to_string()), ("created", crate::sessions::stamp(crate::skillcare::now()).chars().take(10).collect::<String>())];
    if crate::skills::exists(ctx, &d.name) {
        let n = patch(ctx, &d.name, &d.steps, &format!("the signal {} came again", d.signal));
        return (n > 0).then(|| format!("{} (patched: {} new step{})", d.name, n, if n == 1 { "" } else { "s" }));
    }
    crate::skills::write_meta(ctx, &d.name, &d.description, &d.body, &meta).ok()?;
    crate::skillcare::log_change(ctx, &d.name, "created", &format!("{}: {}", d.signal, d.detail));
    // the knowledge graph learns the skill, so the lookup at the next session start finds it with `memory_find`
    crate::memory::Memory::open(&ctx.root).note(&format!("skills/{}", d.name), &format!("Skill {} ({}, {}): {}", d.name, project, d.topic, d.description));
    let _ = crate::inbox::push(ctx, "skill_learned", &format!("Skill {} learned", d.name), &format!("signal: {}, {}", d.signal, d.detail), "", "auto skill", &d.name);
    Some(format!("{} (new: {})", d.name, d.detail))
}

/// After a successful turn: write a skill when a signal says it pays off, or patch the skill that the signal names
/// again. Returns a line for the person, or `None` when nothing changed. `session` is the id of the chat session.
/// `taint` is the source that tainted the session (fetched pages, web text), if any: a tainted session writes and
/// patches nothing and records no turn, because the playbook would carry outside text into a later system prompt.
/// The work file is locked for the whole call and holds the turns per session, so two sessions do not reset each other.
pub fn observe(ctx: &Ctx, session: &str, request: &str, trace: &[crate::tools::Call], taint: Option<&str>) -> Option<String> {
    if !ctx.cfg["auto_skills"].as_bool().unwrap_or(true) || taint.is_some() {
        return None;
    }
    let request = crate::tools::guard(ctx, request);
    let _lock = lock(ctx);
    let mut state = load(ctx);
    let mut turns: Vec<Value> = state["sessions"][session]["turns"].as_array().cloned().unwrap_or_default();
    let mut seen: BTreeSet<String> = state["seen"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let had_seen = state["seen"].is_array();
    let langs = languages_in(trace);
    let new_langs: Vec<String> = if had_seen { langs.iter().filter(|l| !seen.contains(*l)).cloned().collect() } else { Vec::new() };
    seen.extend(langs.iter().cloned());
    let project = project_name(ctx);
    let steps = step_lines(ctx, trace, 12);
    let worked = crate::skills::worked(trace, MIN_CALLS).is_some();
    let mut out: Option<String> = None;
    let mut clear = false;

    if is_acceptance(&request) {
        // signal 2: a long iteration that the person accepted
        let group = best_group(&turns);
        if group.len() >= MIN_ITERATION {
            let members: Vec<&Value> = group.iter().map(|&i| &turns[i]).collect();
            let topic = topic_of(&members);
            let name = name_of(&topic, &project);
            let mut body = format!("# {} for {}\n\nThe person accepted this after {} turns (\"{}\"). Use this skill when the work is revised later.\n\n## What the person asked for, in order\n\n",
                                   topic, project, members.len(), request.chars().take(60).collect::<String>());
            for (i, m) in members.iter().enumerate() {
                body.push_str(&format!("{}. {}\n", i + 1, m["req"].as_str().unwrap_or("")));
            }
            let mut files: Vec<String> = Vec::new();
            let mut all_steps: Vec<String> = Vec::new();
            for m in &members {
                for f in m["files"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) { if !files.iter().any(|x| x == f) { files.push(f.to_string()); } }
                for s in m["steps"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) { if !all_steps.iter().any(|x| x == s) { all_steps.push(s.to_string()); } }
            }
            if !files.is_empty() {
                body.push_str("\n## Files\n\n");
                for f in files.iter().take(12) { body.push_str(&format!("- {}\n", f)); }
            }
            if !all_steps.is_empty() {
                body.push_str("\n## Steps that worked\n\n");
                for (i, s) in all_steps.iter().rev().take(12).collect::<Vec<_>>().into_iter().rev().enumerate() { body.push_str(&format!("{}. {}\n", i + 1, s)); }
            }
            let detail = format!("{} turns on {}, then \"{}\"", members.len(), if files.is_empty() { "the same topic".to_string() } else { "the same files".to_string() }, request.chars().take(40).collect::<String>());
            out = create(ctx, Draft { description: format!("{} for {}: the version the person accepted after {} turns. Use it when this work is revised.", topic, project, members.len()),
                                       name, body, signal: "accepted", detail, topic, steps: all_steps }, session);
            clear = true;
        }
    } else if worked {
        // A skill is written or patched only on a signal. A turn that merely matches a skill changes nothing.
        let (high, _) = crate::skilluse::thresholds(ctx);
        let hit = crate::skilluse::score_skills(ctx, &request, &[], high).into_iter().next();
        let repeats = crate::repeats::count_of(ctx, &request);
        if hit.is_none() && !new_langs.is_empty() {
            // signal 1: a language or framework the project had not used before
            let lang = &new_langs[0];
            if let Some(body) = crate::skills::playbook(ctx, &request, trace, MIN_CALLS) {
                let name = name_of(lang, &project);
                out = create(ctx, Draft { description: format!("How {} work is done in the {} project: the steps that worked when {} came up for the first time.", lang, project, lang),
                                           name, body, signal: "language", detail: format!("{} was new in this project", lang), topic: lang.clone(), steps: steps.clone() }, session);
            }
        } else if repeats >= crate::repeats::THRESHOLD {
            // signal 3: the same procedure for the third time. A skill that matches this request gets the new steps.
            if let Some(hit) = hit {
                let n = patch(ctx, &hit.name, &steps, "the same procedure came a third time or more, and the skill matches it");
                if n > 0 {
                    out = Some(format!("{} (patched: {} new step{})", hit.name, n, if n == 1 { "" } else { "s" }));
                }
            } else if let Some(body) = crate::skills::playbook(ctx, &request, trace, MIN_CALLS) {
                let topic = crate::skills::slug(&request).replace('-', " ");
                let name = name_of(&topic, &project);
                let short: String = request.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(100).collect();
                out = create(ctx, Draft { description: format!("{}: the procedure that worked, written after the third time for the {} project.", short, project),
                                           name, body, signal: "repeat", detail: format!("asked {} times", repeats), topic, steps: steps.clone() }, session);
            }
        }
    }

    state["seen"] = json!(seen);
    if clear {
        turns.clear();
    } else if !is_acceptance(&request) {
        turns.push(json!({"w": word_set(&request), "files": files_in(trace), "steps": step_lines(ctx, trace, 8),
                          "req": request.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect::<String>()}));
        let from = turns.len().saturating_sub(KEEP_TURNS);
        turns = turns.split_off(from);
    }
    if !state["sessions"].is_object() {
        state["sessions"] = json!({});
    }
    state["sessions"][session] = json!({"turns": turns, "at": crate::skillcare::now()});
    // keep the 8 newest sessions
    let mut all: Vec<(String, u64)> = state["sessions"].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), v["at"].as_u64().unwrap_or(0))).collect()).unwrap_or_default();
    if all.len() > 8 {
        all.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
        for (k, _) in all.into_iter().skip(8) {
            state["sessions"].as_object_mut().map(|o| o.remove(&k));
        }
    }
    save(ctx, &state);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(tag: &str) -> (Ctx, PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-skillworth-{}-{}", tag, std::process::id())).join("laertes");
        let _ = fs::remove_dir_all(dir.parent().unwrap());
        fs::create_dir_all(dir.join(".penelope")).unwrap();
        (crate::config::load(&dir.join(".penelope")), dir)
    }

    fn call(tool: &str, detail: &str) -> crate::tools::Call {
        (tool.to_string(), detail.to_string(), true, "ok".to_string())
    }

    fn edits(files: &[&str]) -> Vec<crate::tools::Call> {
        files.iter().map(|f| call("edit", &format!("{} change the layout", f))).collect()
    }

    #[test]
    fn acceptance_phrases_and_negations() {
        for t in ["passt", "Perfekt, so bleibt es", "gefällt mir", "That's it", "yes, that’s it!", "looks good to me"] { assert!(is_acceptance(t), "{}", t); }
        for t in ["passt nicht", "that is not it, looks good aside from the header but wrong", "perfekt aber der Rand fehlt", "make the header bigger", ""] { assert!(!is_acceptance(t), "{}", t); }
        assert!(!is_acceptance("perfect perfect perfect perfect perfect perfect perfect perfect perfect perfect perfect perfect perfect"), "a long text is no reply");
    }

    #[test]
    fn languages_come_from_extensions_and_framework_words() {
        let trace = vec![call("write", "src/main.rs fn main"), call("edit", "app/page.tsx add react component"), call("run", "cargo build"), call("read", "README.md")];
        assert_eq!(languages_in(&trace), vec!["rust", "typescript", "react"]);
        assert!(languages_in(&[call("read", "Cargo.lock"), call("run", "ls -la")]).is_empty());
    }

    #[test]
    fn a_new_language_writes_a_skill_with_its_signal_and_the_second_time_nothing() {
        let (ctx, dir) = setup("lang");
        fs::write(dir.join("main.py"), "print(1)").unwrap();
        seed_seen(&ctx);
        let py = vec![call("write", "tool.py def x"), call("edit", "tool.py def y"), call("run", "python tool.py")];
        assert_eq!(observe(&ctx, "s1", "Add the python helper for the export", &py, None), None, "python was in the project at the start: no signal");
        assert!(crate::skills::list(&ctx).is_empty());
        let rs = vec![call("write", "src/lib.rs pub fn parse"), call("edit", "src/lib.rs pub fn parse2"), call("run", "cargo test")];
        let line = observe(&ctx, "s1", "Add a Rust parser for the log lines", &rs, None).expect("rust is new");
        assert!(line.starts_with("rust-laertes (new: rust was new in this project)"), "{}", line);
        let text = crate::skills::body(&ctx, "rust-laertes").unwrap();
        assert!(text.contains("signal: language") && text.contains("signal_detail: rust was new in this project") && text.contains("sessions: s1") && text.contains("project: laertes"), "{}", text);
        assert!(crate::skillcare::why_text(&ctx, "rust-laertes").unwrap().contains("a language or framework that the project had not used before"));
        assert!(crate::skillcare::changes(&ctx, "rust-laertes").iter().any(|e| e["what"] == "created"));
        assert!(crate::graph::cached(&ctx).find("rust laertes", 5, true).iter().any(|p| format!("{}{}{}", p.id, p.title, p.line).contains("rust-laertes")), "the graph knows the skill");
        // the same language again is no signal, and a turn that only matches the skill patches nothing
        let rs2 = vec![call("write", "src/lib.rs pub fn parse3"), call("edit", "src/lib.rs pub fn other"), call("run", "cargo test --lib")];
        let before = crate::skills::body(&ctx, "rust-laertes").unwrap();
        assert_eq!(observe(&ctx, "s1", "rust in laertes again", &rs2, None), None);
        assert_eq!(crate::skills::body(&ctx, "rust-laertes").unwrap(), before, "a match without a signal leaves the skill alone");
        assert_eq!(crate::skills::list(&ctx).len(), 1);
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_tainted_session_writes_nothing_and_records_no_turn() {
        let (ctx, dir) = setup("taint");
        seed_seen(&ctx);
        let rs = vec![call("write", "src/lib.rs fn a"), call("edit", "src/lib.rs fn b"), call("run", "cargo test")];
        assert_eq!(observe(&ctx, "t1", "Add a Rust parser for the log lines", &rs, Some("fetch https://e.example")), None);
        assert!(crate::skills::list(&ctx).is_empty(), "a tainted turn writes no skill");
        assert!(!load(&ctx)["sessions"]["t1"].is_object(), "and keeps no turn for a later skill");
        // the same turn without taint writes
        assert!(observe(&ctx, "t1", "Add a Rust parser for the log lines", &rs, None).is_some());
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn two_sessions_keep_their_own_turns() {
        let (ctx, dir) = setup("two");
        for a in ["Redo the ui design of the settings page", "Make the ui header calmer"] {
            observe(&ctx, "A", a, &edits(&["ui/a.html"]), None);
        }
        observe(&ctx, "B", "Fix the parser of the log lines", &edits(&["src/p.rs"]), None);
        let state = load(&ctx);
        assert_eq!(state["sessions"]["A"]["turns"].as_array().unwrap().len(), 2, "a turn of session B does not clear session A");
        assert_eq!(state["sessions"]["B"]["turns"].as_array().unwrap().len(), 1);
        assert!(!crate::skills::dir(&ctx).join(".work.lock").exists(), "the lock is released");
        assert!(fs::read_dir(crate::skills::dir(&ctx)).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".tmp-")), "no temporary file is left");
        // 10 sessions keep only the 8 newest
        for i in 0..10 { observe(&ctx, &format!("S{}", i), "Some request about the project files today", &edits(&["x.html"]), None); }
        assert!(load(&ctx)["sessions"].as_object().unwrap().len() <= 8);
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_failed_or_short_turn_creates_nothing() {
        let (ctx, dir) = setup("short");
        seed_seen(&ctx);
        let two = vec![call("write", "a.rs x"), call("write", "b.rs y")];
        assert_eq!(observe(&ctx, "s1", "Write two rust files please now", &two, None), None);
        let bad: Vec<crate::tools::Call> = (0..4).map(|i| ("edit".to_string(), format!("c{}.rs", i), true, "NOT changed. the text does not occur".to_string())).collect();
        assert_eq!(observe(&ctx, "s1", "Edit the rust files with care", &bad, None), None);
        assert!(crate::skills::list(&ctx).is_empty());
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_long_iteration_then_an_acceptance_writes_a_named_skill_with_its_proof() {
        let (ctx, dir) = setup("accept");
        fs::write(dir.join("a.css"), "x").unwrap();
        seed_seen(&ctx);
        let asks = ["Redo the ui design of the settings page", "Make the ui header calmer", "The ui sidebar needs more space", "Use orange accents in the ui", "Round the ui buttons a bit"];
        for a in asks {
            assert_eq!(observe(&ctx, "s9", a, &edits(&["ui/settings.html", "ui/style.css"]), None), None, "the iteration alone writes nothing");
        }
        assert!(crate::skills::list(&ctx).is_empty());
        let line = observe(&ctx, "s9", "passt", &[], None).expect("the acceptance writes the skill");
        assert!(line.starts_with("ui-laertes") || line.contains("-laertes (new: 5 turns on the same files"), "{}", line);
        let list = crate::skills::list(&ctx);
        assert_eq!(list.len(), 1);
        let name = &list[0].0;
        assert!(name.ends_with("-laertes") && name.contains("ui"), "{}", name);
        let text = crate::skills::body(&ctx, name).unwrap();
        assert!(text.contains("signal: accepted") && text.contains("Round the ui buttons a bit") && text.contains("ui/settings.html") && text.contains("sessions: s9"), "{}", text);
        // the state is cleared: an acceptance right after writes nothing more
        assert_eq!(observe(&ctx, "s9", "perfekt", &[], None), None);
        // an acceptance without an iteration writes nothing
        let (ctx2, dir2) = setup("accept2");
        assert_eq!(observe(&ctx2, "s1", "make the header bigger", &edits(&["a.html"]), None), None);
        assert_eq!(observe(&ctx2, "s1", "passt", &[], None), None);
        assert!(crate::skills::list(&ctx2).is_empty());
        let _ = fs::remove_dir_all(dir.parent().unwrap());
        let _ = fs::remove_dir_all(dir2.parent().unwrap());
    }

    #[test]
    fn the_third_identical_request_writes_a_skill_and_a_matching_turn_patches_it() {
        let (ctx, dir) = setup("repeat");
        fs::write(dir.join("x.sh"), "echo").unwrap();
        seed_seen(&ctx);
        let ask = "Run cargo clippy and the tests of this repo and report the result";
        let trace = |extra: &str| vec![call("run", "cargo clippy --all"), call("run", &format!("cargo test {}", extra)), call("read", "target/out.txt")];
        for _ in 0..2 {
            crate::repeats::note(&ctx, ask);
            let mut items: Value = serde_json::from_str(&fs::read_to_string(ctx.root.join("requests.json")).unwrap()).unwrap();
            for i in items["items"].as_array_mut().unwrap() { i["last"] = json!(i["last"].as_u64().unwrap() - 3600); }
            fs::write(ctx.root.join("requests.json"), items.to_string()).unwrap();
            assert_eq!(observe(&ctx, "r1", ask, &trace("a"), None), None, "fewer than 3 asks write nothing");
        }
        crate::repeats::note(&ctx, ask);
        let line = observe(&ctx, "r1", ask, &trace("b"), None).expect("the third time writes a skill");
        assert!(line.contains("new: asked 3 times"), "{}", line);
        let name = crate::skills::list(&ctx)[0].0.clone();
        assert!(crate::skills::body(&ctx, &name).unwrap().contains("signal: repeat"));
        // the fourth time the skill matches: the new call is merged, the known ones are not repeated
        let patched = observe(&ctx, "r1", ask, &trace("--release"), None).expect("patch");
        assert!(patched.contains("patched: 1 new step"), "{}", patched);
        let body = crate::skills::body(&ctx, &name).unwrap();
        assert!(body.contains("## Added") && body.contains("cargo test --release"), "{}", body);
        assert!(crate::skillcare::changes(&ctx, &name).iter().any(|e| e["what"].as_str().unwrap().starts_with("merged 1 new step")));
        // a locked skill is not patched
        crate::skillcare::set_flag(&ctx, &name, "locked", true).unwrap();
        assert_eq!(observe(&ctx, "r1", ask, &trace("--locked"), None), None);
        assert!(!crate::skills::body(&ctx, &name).unwrap().contains("--locked"));
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn auto_skills_off_and_names_stay_valid() {
        let (mut ctx, dir) = setup("off");
        ctx.cfg["auto_skills"] = json!(false);
        seed_seen(&ctx);
        assert_eq!(observe(&ctx, "s", "write rust", &[call("write", "a.rs"), call("write", "b.rs"), call("write", "c.rs")], None), None);
        assert!(crate::skills::valid_name(&name_of("rust in", "laertes")) && crate::skills::valid_name(&name_of("", "laertes")));
        assert!(name_of(&"verylongtopicword ".repeat(10), "laertes").len() <= 48);
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }
}
