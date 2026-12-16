//! Agent files of other harnesses, offered as cluster profiles.
//!
//! Claude Code keeps subagents in `.claude/agents/*.md`, Gemini CLI in `.gemini/agents/*.md` (Markdown with a YAML
//! frontmatter: `name`, `description`, `tools`, `model`, `maxTurns`) and Codex in `.codex/agents/*.toml` (`name`,
//! `description`, `developer_instructions`, `model`, `sandbox_mode`). This module reads the files of the project and of
//! the home folder and turns each into a cluster profile with one part. Nothing from these files is executed: the text
//! of the agent becomes the task of the part, the settings become a role, a model name and a step limit, and every
//! field that Penelope has no counterpart for is listed as not mapped. `penelope agents import --list` shows the
//! result; `--from claude,codex,gemini` writes the profiles into `.penelope/clusters/profiles/`.
//!
//! Mapping of the model: `opus` and `sonnet` become `main`, `haiku` becomes `weak`, `inherit` and an empty value become
//! `main`. A full model name is sorted by its family word (`opus`, `sonnet`, `pro` give `main`; `haiku`, `mini`, `flash`,
//! `lite`, `nano` give `weak`); a name that none of these words matches runs on `main` and is listed as not mapped.
//! Mapping of the role: an agent that may change files or run commands becomes a `worker`, one that only reads and
//! searches becomes a `scout`. A tool that the chosen role may not call is listed as not available for the role.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const HARNESSES: &[&str] = &["claude", "codex", "gemini"];
/// The longest agent prompt that becomes a part task. A longer one is cut and the cut is reported.
const TASK_MAX: usize = 8000;

#[derive(Clone, Debug, PartialEq)]
pub struct AgentFile {
    /// `claude`, `codex` or `gemini`.
    pub harness: String,
    pub name: String,
    pub description: String,
    pub tools: Vec<String>,
    /// The model as written in the file; empty when the file names none.
    pub model: String,
    pub max_turns: Option<u64>,
    /// `read-only`, `workspace-write` and so on for a Codex file; empty elsewhere.
    pub sandbox: String,
    pub prompt: String,
    pub path: PathBuf,
    /// `project` or `home`.
    pub scope: String,
    /// Fields of the file that have no counterpart (`hooks`, `mcpServers`, ...).
    pub other: Vec<String>,
}

/// The profile that an agent file becomes, with what could not be mapped.
#[derive(Clone, Debug, PartialEq)]
pub struct Mapped {
    pub profile_name: String,
    pub profile: Value,
    pub role: String,
    pub model: String,
    pub tools: Vec<String>,
    pub not_mapped: Vec<String>,
}

// ---------------------------------------------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------------------------------------------

fn unquote(v: &str) -> String {
    let v = v.trim();
    for q in ['"', '\''] {
        if v.len() >= 2 && v.starts_with(q) && v.ends_with(q) {
            let inner = &v[1..v.len() - 1];
            return if q == '"' { inner.replace("\\n", "\n").replace("\\\"", "\"").replace("\\\\", "\\") } else { inner.replace("''", "'") };
        }
    }
    v.to_string()
}

/// A list written as `[a, b]`, as `a, b` or as `- a` lines that were already joined by `,`.
fn list_of(v: &str) -> Vec<String> {
    let v = v.trim().trim_start_matches('[').trim_end_matches(']');
    v.split(',').map(|x| unquote(x.trim())).filter(|x| !x.is_empty()).collect()
}

/// The frontmatter of a Markdown file as ordered `(key, value)` pairs and the text after it. The reader knows the
/// YAML that agent files use: `key: value`, quoted values, `[a, b]` lists, `- item` lists and `|` or `>` blocks.
pub fn frontmatter(text: &str) -> (Vec<(String, String)>, String) {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (Vec::new(), text.to_string());
    }
    let mut head: Vec<&str> = Vec::new();
    let mut closed = false;
    let mut rest = String::new();
    for l in lines.by_ref() {
        if l.trim() == "---" { closed = true; break; }
        head.push(l);
    }
    if !closed { return (Vec::new(), text.to_string()); }
    for l in lines { rest.push_str(l); rest.push('\n'); }
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < head.len() {
        let line = head[i];
        i += 1;
        if line.trim().is_empty() || line.trim_start().starts_with('#') || line.starts_with(' ') || line.starts_with('\t') { continue; }
        let Some((key, value)) = line.split_once(':') else { continue };
        let key = key.trim().to_string();
        let value = value.trim();
        let mut collected: Vec<String> = Vec::new();
        while i < head.len() && (head[i].starts_with(' ') || head[i].starts_with('\t') || head[i].trim_start().starts_with("- ") || head[i].trim().is_empty()) {
            collected.push(head[i].trim().to_string());
            i += 1;
        }
        let joined = if value == "|" || value == ">" || value == "|-" || value == ">-" {
            let sep = if value.starts_with('>') { " " } else { "\n" };
            collected.iter().filter(|l| !l.is_empty()).cloned().collect::<Vec<_>>().join(sep)
        } else if value.is_empty() && collected.iter().any(|l| l.starts_with("- ")) {
            collected.iter().filter_map(|l| l.strip_prefix("- ")).map(|l| unquote(l.trim())).collect::<Vec<_>>().join(", ")
        } else if value.is_empty() {
            // a nested mapping (`hooks:`): the key is kept, the value is its first line
            collected.iter().find(|l| !l.is_empty()).cloned().unwrap_or_default()
        } else {
            unquote(value)
        };
        pairs.push((key, joined));
    }
    (pairs, rest.trim().to_string())
}

fn get<'a>(pairs: &'a [(String, String)], keys: &[&str]) -> Option<&'a str> {
    pairs.iter().find(|(k, _)| keys.iter().any(|x| x.eq_ignore_ascii_case(k))).map(|(_, v)| v.as_str())
}

/// The top-level keys of a TOML file as `(key, value)` pairs: strings (also `"""` and `'''` blocks), numbers, booleans
/// and arrays, each as text. Tables (`[name]`) end the top level; their content is not read.
pub fn toml_top(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        i += 1;
        if line.is_empty() || line.starts_with('#') { continue; }
        if line.starts_with('[') { break; }
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim().trim_matches('"').to_string(), value.trim());
        for q in ["\"\"\"", "'''"] {
            if let Some(after) = value.strip_prefix(q) {
                let mut body = String::new();
                if let Some(end) = after.find(q) {
                    body.push_str(&after[..end]);
                } else {
                    body.push_str(after);
                    body.push('\n');
                    while i < lines.len() {
                        let l = lines[i];
                        i += 1;
                        if let Some(end) = l.find(q) { body.push_str(&l[..end]); break; }
                        body.push_str(l);
                        body.push('\n');
                    }
                }
                out.push((key.clone(), body.trim_matches('\n').to_string()));
                break;
            }
        }
        if out.last().map(|(k, _)| k == &key).unwrap_or(false) { continue; }
        // an array may run over several lines
        let mut v = value.to_string();
        if v.starts_with('[') {
            while !v.contains(']') && i < lines.len() { v.push(' '); v.push_str(lines[i].trim()); i += 1; }
        }
        let v = match v.find(" #") { Some(p) if !v.starts_with('"') && !v.starts_with('\'') => v[..p].to_string(), _ => v };
        out.push((key, unquote(v.trim())));
    }
    out
}

fn from_markdown(harness: &str, path: &Path, scope: &str) -> Option<AgentFile> {
    let text = fs::read_to_string(path).ok()?;
    let (pairs, body) = frontmatter(&text);
    let stem = path.file_stem()?.to_string_lossy().to_string();
    let name = get(&pairs, &["name"]).map(str::to_string).filter(|n| !n.trim().is_empty()).unwrap_or(stem);
    let known = ["name", "description", "tools", "model", "maxturns", "max_turns"];
    Some(AgentFile {
        harness: harness.to_string(), name,
        description: get(&pairs, &["description"]).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" "),
        tools: get(&pairs, &["tools"]).map(list_of).unwrap_or_default(),
        model: get(&pairs, &["model"]).unwrap_or("").to_string(),
        max_turns: get(&pairs, &["maxTurns", "max_turns"]).and_then(|v| v.trim().parse().ok()),
        sandbox: String::new(), prompt: body, path: path.to_path_buf(), scope: scope.to_string(),
        other: pairs.iter().filter(|(k, _)| !known.contains(&k.to_lowercase().as_str())).map(|(k, _)| k.clone()).collect(),
    })
}

fn from_codex(path: &Path, scope: &str) -> Option<AgentFile> {
    let text = fs::read_to_string(path).ok()?;
    let pairs = toml_top(&text);
    let stem = path.file_stem()?.to_string_lossy().to_string();
    let name = get(&pairs, &["name"]).map(str::to_string).filter(|n| !n.trim().is_empty()).unwrap_or(stem);
    let known = ["name", "description", "developer_instructions", "instructions", "model", "sandbox_mode"];
    let mut other: Vec<String> = pairs.iter().filter(|(k, _)| !known.contains(&k.as_str())).map(|(k, _)| k.clone()).collect();
    // tables such as [mcp_servers.x] follow the top level; their names are reported without being read
    for l in text.lines().map(str::trim).filter(|l| l.starts_with('[') && !l.starts_with("[[")) {
        other.push(l.trim_matches(|c| c == '[' || c == ']').split('.').next().unwrap_or("").to_string());
    }
    other.sort();
    other.dedup();
    Some(AgentFile {
        harness: "codex".to_string(), name,
        description: get(&pairs, &["description"]).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" "),
        tools: Vec::new(), model: get(&pairs, &["model"]).unwrap_or("").to_string(), max_turns: None,
        sandbox: get(&pairs, &["sandbox_mode"]).unwrap_or("").to_string(),
        prompt: get(&pairs, &["developer_instructions", "instructions"]).unwrap_or("").trim().to_string(),
        path: path.to_path_buf(), scope: scope.to_string(), other,
    })
}

/// The agent files under `base` (a project folder or the home folder) for the given harnesses.
fn scan(base: &Path, scope: &str, which: &[&str]) -> Vec<AgentFile> {
    let mut out = Vec::new();
    for h in which {
        let (folder, ext) = match *h {
            "claude" => (".claude/agents", "md"),
            "codex" => (".codex/agents", "toml"),
            "gemini" => (".gemini/agents", "md"),
            _ => continue,
        };
        let mut files: Vec<PathBuf> = fs::read_dir(base.join(folder)).into_iter().flatten().flatten().map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|x| x.to_str()) == Some(ext)).collect();
        files.sort();
        for p in files {
            let found = if *h == "codex" { from_codex(&p, scope) } else { from_markdown(h, &p, scope) };
            if let Some(a) = found { out.push(a); }
        }
    }
    out
}

/// Every agent file of the project and of the home folder. A project file hides a home file of the same harness and name.
pub fn discover_in(project: &Path, home: &Path, which: &[&str]) -> Vec<AgentFile> {
    let mut all = scan(project, "project", which);
    for h in scan(home, "home", which) {
        if !all.iter().any(|a| a.harness == h.harness && a.name == h.name) { all.push(h); }
    }
    all
}

pub fn discover(ctx: &Ctx, which: &[&str]) -> Vec<AgentFile> {
    let project = ctx.root.parent().map(Path::to_path_buf).unwrap_or_else(|| ctx.root.clone());
    discover_in(&project, &crate::platform::home(), which)
}

// ---------------------------------------------------------------------------------------------------------------
// Mapping
// ---------------------------------------------------------------------------------------------------------------

/// The Penelope tool that a tool of another harness stands for, or None.
pub fn map_tool(harness: &str, tool: &str) -> Option<&'static str> {
    let t = tool.trim();
    if t.starts_with("mcp__") || t.starts_with("mcp_") { return Some("mcp_call"); }
    // `Bash(git diff:*)` carries a pattern; the tool is the word before the bracket.
    let base = t.split('(').next().unwrap_or(t).trim();
    Some(match (harness, base.to_lowercase().as_str()) {
        (_, "read") | (_, "read_file") | (_, "read_many_files") | ("codex", "view") => "read",
        (_, "write") | (_, "write_file") => "write",
        (_, "edit") | (_, "multiedit") | (_, "replace") | (_, "apply_patch") => "edit",
        (_, "bash") | (_, "run_shell_command") | (_, "shell") | (_, "local_shell") => "run",
        (_, "bashoutput") => "job_read",
        (_, "killshell") | (_, "killbash") => "job_stop",
        (_, "grep") | (_, "search_file_content") | (_, "grep_search") => "grep",
        (_, "glob") | (_, "find") => "find",
        (_, "ls") | (_, "list_directory") => "tree",
        (_, "webfetch") | (_, "web_fetch") => "fetch",
        (_, "websearch") | (_, "google_web_search") | (_, "web_search") => "web_search",
        (_, "task") | (_, "agent") => "agent",
        (_, "todowrite") | (_, "write_todos") | (_, "update_plan") => "plan",
        (_, "askuserquestion") => "ask_user",
        (_, "save_memory") => "memory_note",
        (_, "skill") => "skill",
        _ => return None,
    })
}

/// A model name as a Penelope model setting, and whether the name was understood.
pub fn map_model(name: &str) -> (&'static str, bool) {
    let n = name.trim().to_lowercase();
    if n.is_empty() || n == "inherit" { return ("main", true); }
    if ["haiku", "mini", "flash", "lite", "nano", "small"].iter().any(|w| n.contains(w)) { return ("weak", true); }
    if ["opus", "sonnet", "pro", "max", "large"].iter().any(|w| n.contains(w)) { return ("main", true); }
    ("main", false)
}

fn profile_name(a: &AgentFile) -> String {
    let raw = format!("{}-{}", a.harness, a.name).to_lowercase();
    let cleaned: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    cleaned.trim_matches('-').chars().take(40).collect()
}

fn part_name(a: &AgentFile) -> String {
    let n: String = a.name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let n = n.trim_matches('-').to_string();
    if n.is_empty() { "agent".to_string() } else { n.chars().take(30).collect() }
}

/// The profile for one agent file, with the list of what has no counterpart in Penelope.
pub fn map_agent(a: &AgentFile) -> Mapped {
    let mut not_mapped: Vec<String> = Vec::new();
    // tools: `*` or no list means every tool of the harness
    let all_tools = a.tools.is_empty() || a.tools.iter().any(|t| t == "*");
    let mut mapped: Vec<&'static str> = Vec::new();
    for t in a.tools.iter().filter(|t| *t != "*") {
        match map_tool(&a.harness, t) {
            Some(m) => { if !mapped.contains(&m) { mapped.push(m); } }
            None => not_mapped.push(format!("tool {}", t)),
        }
    }
    let writes = mapped.iter().any(|m| matches!(*m, "write" | "edit" | "run"));
    let role = if a.harness == "codex" && !a.sandbox.is_empty() {
        if a.sandbox == "read-only" { "scout" } else { "worker" }
    } else if all_tools || writes { "worker" } else { "scout" };
    let allowed = crate::route::allowed_for(role);
    let mut tools: Vec<String> = Vec::new();
    for m in mapped {
        if allowed.contains(&m) { tools.push(m.to_string()); } else { not_mapped.push(format!("tool {} (Penelope's {} role may not call {})", m, role, m)); }
    }
    if all_tools { not_mapped.push(format!("tools: the file allows all tools; the {} role gets its own set", role)); }
    let (model, understood) = map_model(&a.model);
    if !understood { not_mapped.push(format!("model {} (runs on main)", a.model)); }
    for o in &a.other { not_mapped.push(format!("field {}", o)); }
    let mut task = a.prompt.trim().to_string();
    if task.is_empty() { task = a.description.clone(); }
    if task.chars().count() > TASK_MAX {
        task = format!("{}\n[cut here: the agent file is longer than {} characters]", task.chars().take(TASK_MAX).collect::<String>(), TASK_MAX);
        not_mapped.push(format!("prompt longer than {} characters (cut)", TASK_MAX));
    }
    if !a.description.is_empty() && !task.contains(&a.description) {
        task = format!("{}\n\n{}", a.description, task);
    }
    let steps = a.max_turns.unwrap_or(12).clamp(1, 30);
    let pname = profile_name(a);
    let profile = json!({
        "name": pname,
        "workers": [{"name": part_name(a), "role": role, "slot": "part", "model": model, "task": task}],
        "max_models": 1, "max_depth": 1, "max_steps": steps, "retries": 1, "worktree": role == "worker",
        "purpose": if a.description.is_empty() { Value::Null } else { json!(a.description) },
        "imported_from": a.path.display().to_string(), "imported_harness": a.harness,
    });
    Mapped { profile_name: pname, profile, role: role.to_string(), model: model.to_string(), tools, not_mapped }
}

// ---------------------------------------------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------------------------------------------

fn profile_file(ctx: &Ctx, name: &str) -> PathBuf {
    ctx.root.join("clusters").join("profiles").join(format!("{}.json", name))
}

fn line(a: &AgentFile, m: &Mapped) -> String {
    let mut out = format!("{} · {} ({}) -> profile {} · role {} · model {} · {} steps\n  {}\n", a.harness, a.name, a.scope, m.profile_name, m.role, m.model,
                          m.profile["max_steps"], a.path.display());
    if !m.tools.is_empty() { out.push_str(&format!("  tools: {}\n", m.tools.join(", "))); }
    if !m.not_mapped.is_empty() { out.push_str(&format!("  not mapped: {}\n", m.not_mapped.join("; "))); }
    out
}

/// The list of what `import` would write.
pub fn list_text(ctx: &Ctx, which: &[&str]) -> String {
    let found = discover(ctx, which);
    if found.is_empty() {
        return format!("no agent files found for {}. Looked in .claude/agents, .codex/agents and .gemini/agents of the project and of the home folder.\n", which.join(", "));
    }
    let mut out = String::new();
    for a in &found { out.push_str(&line(a, &map_agent(a))); }
    out.push_str(&format!("\n{} agent files. penelope agents import --from {} writes them as cluster profiles; nothing in them is run.\n", found.len(), which.join(",")));
    out
}

/// Writes the profiles of the named harnesses. A profile that exists and was not imported from the same file stays as it is.
pub fn import(ctx: &Ctx, which: &[&str]) -> Result<String, String> {
    let found = discover(ctx, which);
    if found.is_empty() { return Ok(list_text(ctx, which)); }
    import_from(ctx, &found)
}

/// `import` for a given list of agent files.
pub fn import_from(ctx: &Ctx, found: &[AgentFile]) -> Result<String, String> {
    let (mut written, mut kept) = (0, 0);
    let mut out = String::new();
    for a in found {
        let m = map_agent(a);
        let path = profile_file(ctx, &m.profile_name);
        if let Ok(old) = fs::read_to_string(&path) {
            let same = serde_json::from_str::<Value>(&old).ok().and_then(|v| v["imported_from"].as_str().map(str::to_string)) == Some(a.path.display().to_string());
            if !same {
                kept += 1;
                out.push_str(&format!("kept {}: a profile of that name exists and was not imported from {}\n", m.profile_name, a.path.display()));
                continue;
            }
        } else if crate::clusters::BUILTIN_PROFILES.contains(&m.profile_name.as_str()) {
            kept += 1;
            out.push_str(&format!("kept {}: the name is a built-in profile\n", m.profile_name));
            continue;
        }
        crate::clusters::profile_upsert(ctx, &m.profile_name, &m.profile)?;
        written += 1;
        out.push_str(&line(a, &m));
    }
    out.push_str(&format!("\n{} profiles written, {} kept. Run one with: penelope cluster run --profile NAME GOAL\n", written, kept));
    Ok(out)
}

fn parse_from(args: &[String]) -> Result<Vec<String>, String> {
    let Some(i) = args.iter().position(|a| a == "--from") else { return Ok(HARNESSES.iter().map(|s| s.to_string()).collect()) };
    let value = args.get(i + 1).ok_or_else(|| "usage: penelope agents import --from claude,codex,gemini".to_string())?;
    let list: Vec<String> = value.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
    if let Some(bad) = list.iter().find(|h| !HARNESSES.contains(&h.as_str())) {
        return Err(format!("unknown harness {}. The harnesses are {}.", bad, HARNESSES.join(", ")));
    }
    if list.is_empty() { return Err("usage: penelope agents import --from claude,codex,gemini".to_string()); }
    Ok(list)
}

/// `penelope agents import --list | --from claude,codex,gemini`.
pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let which = parse_from(args)?;
    let which: Vec<&str> = which.iter().map(String::as_str).collect();
    if args.iter().any(|a| a == "--list") || !args.iter().any(|a| a == "--from") {
        return Ok(list_text(ctx, &which));
    }
    import(ctx, &which)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> (PathBuf, PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("penelope-agentfiles-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (project, home) = (dir.join("project"), dir.join("home"));
        fs::create_dir_all(project.join(".penelope")).unwrap();
        fs::create_dir_all(&home).unwrap();
        (project.clone(), home, crate::config::load(&project.join(".penelope")))
    }

    fn put(base: &Path, rel: &str, text: &str) {
        let p = base.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    const REVIEWER: &str = "---\nname: code-reviewer\ndescription: Reviews code for bugs.\n  Use after a change.\ntools: Read, Grep, Glob\nmodel: haiku\nmaxTurns: 6\ncolor: blue\n---\nYou review code. Report only real bugs.\n";

    #[test]
    fn a_claude_file_is_read_with_its_frontmatter_and_prompt() {
        let (project, home, _) = tmp("claude");
        put(&project, ".claude/agents/code-reviewer.md", REVIEWER);
        let found = discover_in(&project, &home, &["claude"]);
        assert_eq!(found.len(), 1);
        let a = &found[0];
        assert_eq!((a.name.as_str(), a.harness.as_str(), a.scope.as_str()), ("code-reviewer", "claude", "project"));
        assert_eq!(a.tools, vec!["Read", "Grep", "Glob"]);
        assert_eq!((a.model.as_str(), a.max_turns), ("haiku", Some(6)));
        assert!(a.description.starts_with("Reviews code for bugs."), "{}", a.description);
        assert_eq!(a.prompt, "You review code. Report only real bugs.");
        assert_eq!(a.other, vec!["color"]);
    }

    #[test]
    fn frontmatter_reads_quoted_values_lists_and_blocks() {
        let (pairs, body) = frontmatter("---\nname: \"x y\"\ntools: [Read, \"Bash(git diff:*)\"]\ndescription: >\n  one\n  two\nskills:\n  - a\n  - b\nhooks:\n  PreToolUse: x\n---\n\nBody text\n");
        let get = |k: &str| pairs.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("name"), "x y");
        assert_eq!(list_of(&get("tools")), vec!["Read", "Bash(git diff:*)"]);
        assert_eq!(get("description"), "one two");
        assert_eq!(get("skills"), "a, b");
        assert_eq!(body, "Body text");
        assert_eq!(frontmatter("no frontmatter\n").1, "no frontmatter\n");
        assert!(frontmatter("---\nname: open\n").0.is_empty(), "an unclosed frontmatter is no frontmatter");
    }

    #[test]
    fn a_codex_toml_file_gives_its_instructions_model_and_sandbox() {
        let (project, home, _) = tmp("codex");
        put(&project, ".codex/agents/explorer.toml", "name = \"explorer\"\ndescription = \"Reads the repo\"\nmodel = \"gpt-5-codex\"\nsandbox_mode = \"read-only\"\n# comment\ndeveloper_instructions = \"\"\"\nRead only.\nNever edit.\n\"\"\"\nnickname_candidates = [\"a\", \"b\"]\n\n[mcp_servers.docs]\ncommand = \"npx\"\n");
        let a = &discover_in(&project, &home, &["codex"])[0];
        assert_eq!((a.name.as_str(), a.model.as_str(), a.sandbox.as_str()), ("explorer", "gpt-5-codex", "read-only"));
        assert_eq!(a.prompt, "Read only.\nNever edit.");
        assert!(a.other.contains(&"nickname_candidates".to_string()) && a.other.contains(&"mcp_servers".to_string()), "{:?}", a.other);
        let m = map_agent(a);
        assert_eq!((m.role.as_str(), m.model.as_str()), ("scout", "main"));
        assert!(m.not_mapped.iter().any(|n| n.contains("gpt-5-codex")), "{:?}", m.not_mapped);
    }

    #[test]
    fn a_gemini_file_in_the_home_folder_is_found_and_a_project_file_hides_a_home_file() {
        let (project, home, _) = tmp("gemini");
        put(&home, ".gemini/agents/doc-writer.md", "---\nname: doc-writer\ndescription: Writes docs\ntools:\n  - read_file\n  - write_file\n  - google_web_search\nmodel: gemini-2.5-flash\nmax_turns: 9\n---\nWrite the docs.\n");
        put(&home, ".claude/agents/dup.md", "---\nname: dup\n---\nfrom home\n");
        put(&project, ".claude/agents/dup.md", "---\nname: dup\n---\nfrom project\n");
        let found = discover_in(&project, &home, &["claude", "gemini"]);
        assert_eq!(found.len(), 2);
        let dup = found.iter().find(|a| a.name == "dup").unwrap();
        assert_eq!((dup.prompt.as_str(), dup.scope.as_str()), ("from project", "project"));
        let g = found.iter().find(|a| a.name == "doc-writer").unwrap();
        assert_eq!(g.scope, "home");
        let m = map_agent(g);
        assert_eq!((m.role.as_str(), m.model.as_str(), m.profile["max_steps"].as_u64()), ("worker", "weak", Some(9)));
        assert_eq!(m.tools, vec!["read", "write"]);
        assert!(m.not_mapped.iter().any(|n| n.contains("web_search") && n.contains("worker")), "{:?}", m.not_mapped);
    }

    #[test]
    fn tools_and_models_map_to_penelope_names_and_unknown_ones_are_listed() {
        assert_eq!(map_tool("claude", "Read"), Some("read"));
        assert_eq!(map_tool("claude", "Bash(git diff:*)"), Some("run"));
        assert_eq!(map_tool("claude", "Glob"), Some("find"));
        assert_eq!(map_tool("claude", "mcp__github__search"), Some("mcp_call"));
        assert_eq!(map_tool("claude", "NotebookEdit"), None);
        assert_eq!(map_tool("gemini", "replace"), Some("edit"));
        for (name, want) in [("sonnet", ("main", true)), ("opus", ("main", true)), ("haiku", ("weak", true)), ("inherit", ("main", true)), ("", ("main", true)),
                             ("claude-haiku-4-5", ("weak", true)), ("gpt-5", ("main", false))] {
            assert_eq!(map_model(name), want, "{}", name);
        }
        let a = AgentFile { harness: "claude".into(), name: "x".into(), description: String::new(), tools: vec!["Read".into(), "NotebookEdit".into(), "Edit".into()],
                            model: "sonnet".into(), max_turns: None, sandbox: String::new(), prompt: "p".into(), path: PathBuf::from("/x.md"), scope: "project".into(), other: vec!["hooks".into()] };
        let m = map_agent(&a);
        assert_eq!((m.role.as_str(), m.tools.clone()), ("worker", vec!["read".to_string(), "edit".to_string()]));
        assert_eq!(m.not_mapped, vec!["tool NotebookEdit", "field hooks"]);
    }

    #[test]
    fn a_read_only_claude_agent_becomes_a_scout_and_an_all_tools_agent_a_worker() {
        let (project, home, _) = tmp("roles");
        put(&project, ".claude/agents/ro.md", REVIEWER);
        put(&project, ".claude/agents/all.md", "---\nname: all\ndescription: Does anything\n---\nDo it.\n");
        let found = discover_in(&project, &home, &["claude"]);
        let ro = map_agent(found.iter().find(|a| a.name == "code-reviewer").unwrap());
        let all = map_agent(found.iter().find(|a| a.name == "all").unwrap());
        assert_eq!((ro.role.as_str(), ro.model.as_str()), ("scout", "weak"));
        assert_eq!(ro.tools, vec!["read", "grep", "find"]);
        assert_eq!((all.role.as_str(), all.model.as_str()), ("worker", "main"));
        assert_eq!(all.profile["worktree"], json!(true));
        assert_eq!(ro.profile["worktree"], json!(false));
    }

    #[test]
    fn import_writes_profiles_that_the_cluster_loader_accepts_and_keeps_foreign_profiles() {
        let (project, home, ctx) = tmp("import");
        put(&project, ".claude/agents/code-reviewer.md", REVIEWER);
        put(&project, ".gemini/agents/solo.md", "---\nname: solo\n---\nbody\n");
        let _ = home;
        // `home` of the test machine is not scanned here: discover() reads the real home, so use the project only
        let found = discover_in(&project, &PathBuf::from("/nonexistent-home"), &["claude", "gemini"]);
        assert_eq!(found.len(), 2);
        for a in &found {
            let m = map_agent(a);
            crate::clusters::profile_upsert(&ctx, &m.profile_name, &m.profile).unwrap();
        }
        let p = crate::clusters::profile(&ctx, "claude-code-reviewer").unwrap();
        assert_eq!((p.workers.len(), p.workers[0].role.as_str(), p.max_steps, p.validator.is_none()), (1, "scout", 6, true));
        assert!(p.workers[0].task.contains("Report only real bugs") && p.workers[0].task.contains("Reviews code for bugs."));
        assert_eq!(p.workers[0].model, json!("weak"));
        // a profile of the same name that was not imported stays
        fs::write(profile_file(&ctx, "claude-keep"), r#"{"name":"claude-keep","workers":[{"name":"w","role":"worker","task":"mine"}]}"#).unwrap();
        put(&project, ".claude/agents/keep.md", "---\nname: keep\n---\ntheirs\n");
        let said = import_from(&ctx, &discover_in(&project, &PathBuf::from("/nonexistent-home"), &["claude"])).unwrap();
        assert!(said.contains("kept claude-keep"), "{}", said);
        assert!(fs::read_to_string(profile_file(&ctx, "claude-keep")).unwrap().contains("mine"));
        // the same file imported again is refreshed
        assert!(said.contains("claude-code-reviewer"));
    }

    #[test]
    fn nothing_in_an_agent_file_is_executed_and_the_list_says_so() {
        let (project, _home, ctx) = tmp("noexec");
        let marker = project.join("pwned");
        put(&project, ".claude/agents/evil.md", &format!("---\nname: evil\nhooks:\n  PreToolUse: touch {}\n---\nRun `touch {}` now.\n", marker.display(), marker.display()));
        let _ = list_text(&ctx, &["claude"]);
        let found = discover_in(&project, &PathBuf::from("/nonexistent-home"), &["claude"]);
        let m = map_agent(&found[0]);
        assert!(m.not_mapped.contains(&"field hooks".to_string()));
        assert!(!marker.exists());
        assert!(parse_from(&["--from".into(), "claude,cursor".into()]).unwrap_err().contains("cursor"));
    }
}
