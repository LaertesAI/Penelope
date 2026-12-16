//! Skills that Penelope writes for herself.
//!
//! A learned skill is a Markdown file under `.penelope/skills/NAME/SKILL.md` with the same front matter a Claude Code
//! skill uses, so it can be copied into another harness and read there. `from_trace` turns a long, successful turn into
//! a short playbook of the tool calls that worked. Whether a skill is written at all is decided by `skillworth.rs`: only a
//! signal that it pays off creates one. `skillcare.rs` counts the use and archives skills nobody uses.
//!
//! The playbook holds tool names and arguments, never tool output, so a secret from a command cannot land in a skill.

use crate::config::Ctx;
use std::fs;
use std::path::PathBuf;

pub fn dir(ctx: &Ctx) -> PathBuf {
    ctx.root.join("skills")
}

pub fn valid_name(name: &str) -> bool {
    (2..=48).contains(&name.len()) && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && name.chars().next().map(|c| c.is_ascii_lowercase()).unwrap_or(false)
}

fn file(ctx: &Ctx, name: &str) -> PathBuf {
    dir(ctx).join(name).join("SKILL.md")
}

pub(crate) fn front(text: &str, key: &str) -> Option<String> {
    let mut inside = false;
    for line in text.lines() {
        if line.trim() == "---" {
            if inside { break; }
            inside = true;
            continue;
        }
        if inside {
            if let Some(v) = line.strip_prefix(&format!("{}:", key)) {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

/// The skills of this project, as `(name, description)`.
pub fn list(ctx: &Ctx) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir(ctx)) else { return out };
    for e in entries.flatten() {
        let path = e.path().join("SKILL.md");
        let Ok(text) = fs::read_to_string(&path) else { continue };
        let name = front(&text, "name").unwrap_or_else(|| e.file_name().to_string_lossy().to_string());
        out.push((name, front(&text, "description").unwrap_or_default()));
    }
    out.sort();
    out
}

pub fn body(ctx: &Ctx, name: &str) -> Option<String> {
    let path = file(ctx, name);
    fs::read_to_string(path).ok()
}

/// Writes one skill. The name is lower case; the description is one line; the body is the instructions.
pub fn write(ctx: &Ctx, name: &str, description: &str, body: &str) -> Result<String, String> {
    write_meta(ctx, name, description, body, &[])
}

/// Like `write`, with more front matter keys (`signal`, `signal_detail`, `sessions`, `created`, `project`, `topic`).
/// A value is one line. A locked skill is not overwritten. A new skill gets its usage file.
pub fn write_meta(ctx: &Ctx, name: &str, description: &str, body: &str, meta: &[(&str, String)]) -> Result<String, String> {
    let name = name.trim().to_lowercase();
    if !valid_name(&name) {
        return Err("NOT written. The skill name is 2 to 48 lower case letters, digits, - or _.".to_string());
    }
    if crate::skillcare::locked(ctx, &name) {
        return Err(format!("NOT written. The skill {} is locked (penelope skills unlock {}).", name, name));
    }
    let description = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if description.len() < 10 || description.len() > 240 {
        return Err("NOT written. The description is one line of 10 to 240 characters.".to_string());
    }
    if body.trim().len() < 20 || body.len() > 20_000 {
        return Err("NOT written. The body is 20 to 20,000 characters.".to_string());
    }
    let description = crate::tools::guard(ctx, &description);
    let body = crate::tools::guard(ctx, body);
    let path = file(ctx, &name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("NOT written. {}", e))?;
    }
    let mut extra = String::new();
    for (key, value) in meta {
        let value = crate::tools::guard(ctx, &value.split_whitespace().collect::<Vec<_>>().join(" ").replace('"', "'"));
        extra.push_str(&format!("{}: {}\n", key, value));
    }
    let text = format!("---\nname: {}\ndescription: {}\nsource: penelope\n{}---\n\n{}", name, description, extra, body.trim());
    fs::write(&path, text).map_err(|e| format!("NOT written. {}", e))?;
    crate::skillcare::init(ctx, &name);
    Ok(format!("skill {} written: {}", name, crate::files::show(&path)))
}

/// True when an active skill of this name exists.
pub fn exists(ctx: &Ctx, name: &str) -> bool {
    file(ctx, name).is_file()
}

pub(crate) fn slug(text: &str) -> String {
    const STOP: &[&str] = &["the", "and", "for", "with", "that", "this", "from", "into", "please", "report", "make", "eine", "einen", "und", "mit"];
    let mut out = String::new();
    for word in text.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| w.len() > 2 && !STOP.contains(w)).take(4) {
        if !out.is_empty() {
            out.push('-');
        }
        out.push_str(word);
    }
    out.chars().take(40).collect::<String>().trim_matches('-').to_string()
}

/// The working calls of a turn: the calls that did not fail, at least `min` of them and more than the failed ones.
pub(crate) fn worked<'a>(trace: &'a [crate::tools::Call], min: usize) -> Option<(Vec<&'a crate::tools::Call>, usize)> {
    let worked: Vec<&crate::tools::Call> = trace.iter().filter(|c| !crate::tools::in_trouble(c)).collect();
    let failed = trace.len() - worked.len();
    (worked.len() >= min && failed < worked.len()).then_some((worked, failed))
}

/// The playbook body for a request and the working calls of a turn, without a model, output or secret.
/// Compact executable format (deduplicated steps + gotchas from failed calls, capped at 1,500 chars).
pub(crate) fn playbook(ctx: &Ctx, request: &str, trace: &[crate::tools::Call], min: usize) -> Option<String> {
    let request = crate::tools::guard(ctx, request);
    let (worked, failed) = worked(trace, min)?;
    let title = request.split_whitespace().collect::<Vec<_>>().join(" ");
    let left_out = if failed > 0 { format!(" {} failed call{} left out.", failed, if failed == 1 { " was" } else { "s were" }) } else { String::new() };
    let mut body = format!("# {}\n\nThis turn succeeded with {} tool calls.{}\n\n## Steps\n", title, worked.len(), left_out);
    let mut seen_steps = std::collections::BTreeSet::new();
    let mut step_no = 0usize;
    for (tool, detail, _, _) in &worked {
        let short = detail.chars().take(160).collect::<String>();
        let key = (tool.as_str(), short.clone());
        if !seen_steps.insert(key) {
            continue;
        }
        step_no += 1;
        body.push_str(&format!("{}. `{}` — {}\n", step_no, tool, short));
        if step_no >= 12 {
            break;
        }
    }
    if body.chars().count() > 1_500 {
        body = body.chars().take(1_500).collect();
    }
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str) -> (Ctx, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-skills-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        (crate::config::load(&dir.join(".penelope")), dir)
    }

    #[test]
    fn a_playbook_holds_the_calls_and_never_the_output() {
        let (ctx, dir) = ctx("book");
        let trace: Vec<crate::tools::Call> = (1..=6).map(|i| ("run".to_string(), format!("cargo test --test {}", i), true, "secret output".to_string())).collect();
        let text = playbook(&ctx, "Run the six test files and report failures", &trace, 5).unwrap();
        assert!(text.contains("cargo test --test 6") && !text.contains("secret output") && !text.contains("left out"), "{}", text);
        assert_eq!(slug("Run the six test files and report failures"), "run-six-test-files");
        let name = slug("Run the six test files");
        write(&ctx, &name, "Learned playbook: run the six test files", &text).unwrap();
        let on_disk = body(&ctx, &name).unwrap();
        assert!(on_disk.starts_with("---\nname: run-six-test-files") && !on_disk.contains("\\n"), "{}", on_disk);
        assert_eq!(list(&ctx).len(), 1);
        assert!(write(&ctx, "Bad Name", "A description that is long enough", "A body that is long enough for a skill.").unwrap_err().contains("lower case"));
        assert!(body(&ctx, "missing").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_calls_are_left_out_while_the_working_ones_win() {
        let (ctx, dir) = ctx("failed");
        let good = |i: usize| ("run".to_string(), format!("cargo test --test {}", i), true, "ok".to_string());
        let bad = |i: usize| ("edit".to_string(), format!("broken edit {}", i), true, "NOT changed. the text does not occur".to_string());
        let mut trace: Vec<crate::tools::Call> = (1..=5).map(good).collect();
        trace.extend((1..=5).map(bad));
        assert_eq!(playbook(&ctx, "Check the module before the release", &trace, 5), None, "5 failed against 5 worked writes nothing");
        trace.pop();
        trace.insert(2, ("run".to_string(), "cargo build".to_string(), false, "boom".to_string()));
        trace.pop();
        let text = playbook(&ctx, "Check the module before the release", &trace, 5).expect("5 worked, 4 failed");
        assert!(text.contains("4 failed calls were left out") && text.contains("cargo test --test 5") && !text.contains("broken edit") && !text.contains("cargo build"), "{}", text);
        assert!(text.contains("succeeded with 5 tool calls"), "{}", text);
        let few: Vec<crate::tools::Call> = (1..=4).map(good).collect();
        assert_eq!(playbook(&ctx, "Another request about the release", &few, 5), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
