//! What the phone page may do to the Blobs of this PC beyond a message: add one, archive one, and see who asked whom.
//!
//! The server checks the same things, but a command from the network is never trusted: every name, role and folder is
//! checked again here. Removing archives only, so nothing on the disk is lost.

use crate::{agentchat, agents, config::Ctx};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

/// Named in every heartbeat. The page shows its add and remove buttons only when the PC names the feature.
pub const FEATURES: [&str; 2] = ["manage_blobs", "answer_asks"];

const ROLES: [&str; 4] = ["orchestrator", "lead", "worker", "judge"];
const MAX_DELEGATIONS: usize = 40;
const MAX_STEPS: usize = 8;
const LOG_TAIL: u64 = 64 * 1024;

pub fn is_manage(action: &str) -> bool {
    matches!(action, "create_blob" | "delete_blob")
}

pub fn run(ctx: &Ctx, action: &str, target: &str, text: &str) -> Result<String, String> {
    match action {
        "create_blob" => create(ctx, target, text),
        "delete_blob" => archive(ctx, target),
        _ => Err("Diese Aktion gibt es nicht.".to_string()),
    }
}

fn valid_name(raw: &str) -> Result<String, String> {
    let name = raw.trim().to_string();
    let first = name.chars().next().map(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).unwrap_or(false);
    if !first || name.len() > 32 || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-') {
        return Err("Der Name darf 1 bis 32 Kleinbuchstaben, Ziffern, _ oder - enthalten.".to_string());
    }
    Ok(name)
}

fn names(ctx: &Ctx, list: &str) -> Vec<String> {
    agents::rows_json(ctx)[list]
        .as_array()
        .map(|rows| rows.iter().filter_map(|r| r["name"].as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// A folder of the project, named relative to it. It has to exist, and links must not lead out of the project. Folders
/// that start with a dot are refused: `.penelope` holds the approvals of the person, `.git` the hooks.
fn project_folder(project: &Path, raw: &str) -> Result<Option<PathBuf>, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "." {
        return Ok(None);
    }
    let refused = || "Der Ordner muss im Projekt dieses PCs liegen und darf nicht mit einem Punkt beginnen.".to_string();
    let relative = Path::new(raw);
    let plain = relative.components().all(|c| match c {
        Component::Normal(part) => !part.to_string_lossy().starts_with('.'),
        _ => false,
    });
    if !plain || raw.contains('\\') || raw.contains(':') || raw.starts_with('~') {
        return Err(refused());
    }
    let base = project.canonicalize().map_err(|e| format!("Das Projekt ist nicht lesbar: {e}"))?;
    let real = base.join(relative).canonicalize().map_err(|_| format!("Den Ordner {raw} gibt es im Projekt nicht."))?;
    if !real.is_dir() {
        return Err(format!("{raw} ist kein Ordner."));
    }
    let inside = real.strip_prefix(&base).map_err(|_| refused())?;
    if inside.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')) {
        return Err(refused());
    }
    Ok(Some(real))
}

fn create(ctx: &Ctx, target: &str, text: &str) -> Result<String, String> {
    let name = valid_name(target)?;
    let wish: Value = serde_json::from_str(text).map_err(|_| "Die Angaben zum neuen Blob sind nicht lesbar.".to_string())?;
    let role = wish["role"].as_str().unwrap_or("worker");
    if !ROLES.contains(&role) {
        return Err("Rolle muss orchestrator, lead, worker oder judge sein.".to_string());
    }
    // The page says "fixed" for what the registry calls "main".
    let route = match wish["route_mode"].as_str().unwrap_or("triangle") {
        "triangle" => "triangle",
        "auto" => "auto",
        "fixed" | "main" => "main",
        _ => return Err("Diese Modell-Route gibt es nicht.".to_string()),
    };
    let project = ctx.root.parent().unwrap_or(&ctx.root);
    let folder = project_folder(project, wish["folder"].as_str().unwrap_or(""))?;
    if names(ctx, "active").contains(&name) {
        return Err(format!("Einen Blob namens {name} gibt es schon."));
    }
    if agents::load(ctx, &name).is_some() {
        return Err(format!("{name} liegt im Archiv. Hole den Blob am PC zurück oder nimm einen anderen Namen."));
    }
    let spec = agents::Spec {
        name: name.clone(),
        role: role.to_string(),
        thinking: "high".to_string(),
        goal: String::new(),
        max_sub_agents: 3,
        max_parallel: 2,
        max_steps: 64,
        budget_eur: 0.0,
        model: String::new(),
        verify: true,
        language: "de".to_string(),
        mcp: Vec::new(),
        ..Default::default()
    };
    agents::save(ctx, &spec)?;
    let set = agents::set_route_mode(ctx, &name, route).and_then(|_| match &folder {
        Some(dir) => agents::set_workspace(ctx, &name, &dir.to_string_lossy(), None),
        None => Ok(Value::Null),
    });
    if let Err(e) = set {
        // Half a Blob would work in the wrong folder.
        let _ = agents::remove(ctx, &name);
        return Err(e);
    }
    Ok(format!("{name} ist angelegt."))
}

fn archive(ctx: &Ctx, target: &str) -> Result<String, String> {
    let name = valid_name(target)?;
    if !names(ctx, "active").contains(&name) {
        return Err(format!("Einen Blob namens {name} gibt es nicht."));
    }
    if agentchat::is_busy(ctx, &name) {
        return Err(format!("{name} arbeitet gerade. Stoppe den Lauf zuerst."));
    }
    agents::set_archived(ctx, &name, true)?;
    Ok(format!("{name} liegt jetzt im Archiv."))
}

/// The last finished steps of the message this Blob works on (or worked on last), oldest first: `{"text","ok"}`.
pub fn last_steps(ctx: &Ctx, name: &str) -> Vec<Value> {
    let items = agentchat::conversation(ctx, name, 200);
    let from = items.iter().rposition(|i| i["role"] == "user").map_or(0, |i| i + 1);
    let steps: Vec<Value> = items[from..].iter()
        .filter(|i| i["role"] == "tool")
        .map(|i| {
            let detail = i["detail"].as_str().unwrap_or("");
            // Raw arguments of a tool say nothing to a reader.
            let detail = if detail.trim_start().starts_with('{') { "" } else { detail };
            json!({"text": short(&format!("{} {}", i["name"].as_str().unwrap_or(""), detail), 100), "ok": i["ok"] != false})
        })
        .collect();
    steps[steps.len().saturating_sub(MAX_STEPS)..].to_vec()
}

/// The files this Blob changed in its conversation, relative to the project. Paths outside the project are left out.
pub fn changed_files(ctx: &Ctx, name: &str) -> Vec<String> {
    let project = ctx.root.parent().unwrap_or(&ctx.root);
    let mut out: Vec<String> = Vec::new();
    for item in agentchat::conversation(ctx, name, 400) {
        let tool = item["name"].as_str().unwrap_or("").to_ascii_lowercase();
        if item["role"] != "tool" || item["ok"] == false || !matches!(tool.as_str(), "write" | "edit" | "multiedit" | "notebookedit" | "undo") {
            continue;
        }
        let raw = item["detail"].as_str().unwrap_or("").trim();
        // A cut path or the raw arguments of a tool are no path.
        if raw.is_empty() || raw.starts_with('{') || raw.chars().count() >= 160 {
            continue;
        }
        let path = Path::new(raw);
        let relative = if path.is_absolute() {
            match path.strip_prefix(project) {
                Ok(rest) => rest,
                Err(_) => continue,
            }
        } else {
            path
        };
        if relative.components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
            continue;
        }
        let shown = short(&relative.to_string_lossy(), 200);
        if !shown.is_empty() && !out.contains(&shown) {
            out.push(shown);
        }
    }
    let skip = out.len().saturating_sub(50);
    out.split_off(skip)
}

/// The JSON lines at the end of a log. A line that was cut or is still being written is left out.
fn log_tail(path: &Path) -> Vec<Value> {
    let Ok(mut file) = std::fs::File::open(path) else { return Vec::new() };
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = size.saturating_sub(LOG_TAIL);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err() || file.take(LOG_TAIL).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    String::from_utf8_lossy(&bytes).lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(Value::is_object).collect()
}

/// Text for the server: secrets and personal data masked, one line, cut at `limit` characters.
pub(crate) fn short(text: &str, limit: usize) -> String {
    let (text, _) = crate::privacy::mask(text);
    let (text, _) = crate::privacy::mask_pii(&text);
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    let mut cut: String = line.chars().take(limit.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// The last thing a Blob or the person said in the Blob's chat, as (text, time).
pub fn last_line(ctx: &Ctx, name: &str) -> (String, Value) {
    let last = agentchat::conversation(ctx, name, 1).pop().unwrap_or(Value::Null);
    (short(last["text"].as_str().unwrap_or(""), 150), last["t"].clone())
}

/// What one Blob asked another to do, newest last. `done` means the other one has answered since.
pub fn delegations(ctx: &Ctx) -> Vec<Value> {
    let blobs = names(ctx, "active");
    let mut out: Vec<(f64, Value)> = Vec::new();
    for to in &blobs {
        let dir = agentchat::agent_dir(ctx, to);
        let mut answered: HashMap<String, f64> = HashMap::new();
        for r in log_tail(&dir.join("replies.jsonl")) {
            let (Some(back), Some(t)) = (r["to"].as_str(), r["t"].as_f64()) else { continue };
            let latest = answered.entry(back.to_string()).or_insert(t);
            *latest = latest.max(t);
        }
        for ask in log_tail(&dir.join("inbox.jsonl")) {
            let (Some(from), Some(t)) = (ask["from"].as_str(), ask["t"].as_f64()) else { continue };
            if from == to || !blobs.iter().any(|b| b == from) {
                continue;
            }
            let done = answered.get(from).is_some_and(|at| *at >= t);
            out.push((t, json!({"from": from, "to": to, "text": ask["text"].as_str().unwrap_or(""), "at": ask["t"], "done": done})));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    let skip = out.len().saturating_sub(MAX_DELEGATIONS);
    out.into_iter()
        .skip(skip)
        .map(|(_, mut row)| {
            let text = short(row["text"].as_str().unwrap_or(""), 300);
            row["text"] = json!(text);
            row
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_gets_the_steps_of_the_current_message_only() {
        let root = std::env::temp_dir().join(format!("penelope-steps-{}", std::process::id())).join(".penelope");
        let ctx = crate::config::load(&root);
        let dir = root.join("agents").join("kai");
        std::fs::create_dir_all(&dir).unwrap();
        let mut lines = vec![json!({"role": "user", "text": "old"}), json!({"role": "tool", "name": "read", "detail": "old.rs", "ok": true}), json!({"role": "user", "text": "new"})];
        lines.extend((0..9).map(|n| json!({"role": "tool", "name": "read", "detail": format!("{}.rs", n), "ok": n != 8})));
        lines.push(json!({"role": "tool", "name": "ask", "detail": "{\"raw\": 1}", "ok": true}));
        std::fs::write(dir.join("conversation.jsonl"), lines.iter().map(|l| l.to_string() + "\n").collect::<String>()).unwrap();
        let steps = last_steps(&ctx, "kai");
        assert_eq!(steps.len(), MAX_STEPS, "{:?}", steps);
        assert_eq!((&steps[0]["text"], &steps[6]["ok"], &steps[7]["text"]), (&json!("read 2.rs"), &json!(false), &json!("ask")));
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }
    use std::fs;

    fn project(tag: &str) -> (PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("penelope-remote-blobs-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".penelope")).unwrap();
        fs::create_dir_all(dir.join("docs/plan")).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        (dir, ctx)
    }

    fn row(ctx: &Ctx, name: &str) -> Value {
        agents::rows_json(ctx)["active"].as_array().unwrap().iter().find(|r| r["name"] == name).cloned().unwrap_or(Value::Null)
    }

    #[test]
    fn a_blob_is_added_with_its_role_route_and_folder() {
        let (dir, ctx) = project("add");
        run(&ctx, "create_blob", "nora", r#"{"role":"lead","folder":"docs/plan","route_mode":"fixed"}"#).unwrap();
        let nora = row(&ctx, "nora");
        assert_eq!(nora["role"], "lead");
        assert_eq!(nora["route_mode"], "main");
        assert_eq!(PathBuf::from(nora["workspace_dir"].as_str().unwrap()), dir.join("docs/plan").canonicalize().unwrap());
        // The same name twice is refused and changes nothing.
        assert!(run(&ctx, "create_blob", "nora", r#"{"role":"judge"}"#).is_err());
        assert_eq!(row(&ctx, "nora")["role"], "lead");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_folder_outside_the_project_makes_no_blob() {
        let (dir, ctx) = project("folder");
        fs::create_dir_all(dir.join(".git/hooks")).unwrap();
        fs::write(dir.join("docs/file.txt"), "x").unwrap();
        let mut bad = vec!["..", "../x", "docs/../..", "/etc", "~", "~/x", "C:/x", "C:\\x", ".penelope", "docs/.x", ".git/hooks", "missing", "docs/file.txt"];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", dir.join("link")).unwrap();
            std::os::unix::fs::symlink(dir.join(".penelope"), dir.join("state")).unwrap();
            bad.extend(["link", "state"]);
        }
        for folder in bad {
            let text = json!({"role": "worker", "folder": folder}).to_string();
            assert!(run(&ctx, "create_blob", "eve", &text).is_err(), "{folder}");
            assert!(agents::load(&ctx, "eve").is_none(), "{folder}");
        }
        assert!(!dir.join("missing").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bad_names_roles_routes_and_texts_are_refused() {
        let (dir, ctx) = project("bad");
        for name in ["", "../x", "A", "a b", "-a", "a/b", &"a".repeat(33)] {
            assert!(run(&ctx, "create_blob", name, "{}").is_err(), "{name:?}");
            assert!(run(&ctx, "delete_blob", name, "").is_err(), "{name:?}");
        }
        for text in ["", "no json", r#"{"role":"root"}"#, r#"{"route_mode":"swarm"}"#] {
            assert!(run(&ctx, "create_blob", "eve", text).is_err(), "{text:?}");
        }
        assert!(run(&ctx, "wipe", "eve", "").is_err());
        assert!(agents::load(&ctx, "eve").is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn removing_archives_and_keeps_the_files() {
        let (dir, ctx) = project("remove");
        run(&ctx, "create_blob", "nora", "{}").unwrap();
        let notes = agentchat::agent_dir(&ctx, "nora").join("conversation.jsonl");
        fs::create_dir_all(notes.parent().unwrap()).unwrap();
        fs::write(&notes, "{\"role\":\"user\",\"text\":\"hi\",\"t\":5}\n").unwrap();
        assert_eq!(last_line(&ctx, "nora"), ("hi".to_string(), json!(5)));
        run(&ctx, "delete_blob", "nora", "").unwrap();
        assert!(row(&ctx, "nora").is_null());
        assert!(agents::load(&ctx, "nora").is_some() && notes.is_file());
        assert!(run(&ctx, "delete_blob", "nora", "").is_err());
        assert!(run(&ctx, "create_blob", "nora", "{}").unwrap_err().contains("Archiv"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn delegations_show_blobs_only_with_their_answers_and_no_secret() {
        let (dir, ctx) = project("ask");
        for name in ["boss", "nora"] {
            run(&ctx, "create_blob", name, "{}").unwrap();
        }
        let nora = agentchat::agent_dir(&ctx, "nora");
        fs::create_dir_all(&nora).unwrap();
        let key = format!("sk-ant-api03-{}", "aB3dE6gH9k".repeat(9));
        fs::write(
            nora.join("inbox.jsonl"),
            format!(
                "{}\n{}\n{}\n{{\"from\":\"bo",
                json!({"from": "boss", "text": "first", "t": 10}),
                json!({"from": "session-1", "text": "of the person", "t": 11}),
                json!({"from": "boss", "text": format!("use {key}"), "t": 30}),
            ),
        )
        .unwrap();
        fs::write(nora.join("replies.jsonl"), format!("{}\n", json!({"from": "nora", "to": "boss", "text": "ok", "t": 20}))).unwrap();
        let rows = delegations(&ctx);
        assert_eq!(rows.len(), 2);
        assert_eq!((&rows[0]["from"], &rows[0]["to"], &rows[0]["done"]), (&json!("boss"), &json!("nora"), &json!(true)));
        assert_eq!(rows[1]["done"], false);
        assert!(!rows[1]["text"].as_str().unwrap().contains(&key));
        fs::remove_dir_all(dir).unwrap();
    }
}
