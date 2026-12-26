//! Files and commands that Penelope's own tools keep away from a model.
//!
//! Penelope trusts a few files for its decisions: the settings (`config.json`), the agents (`agents.json`, with
//! `user_desktop` and `mail_access`), the factories (`factories.json`) and the state folder. A model must not write them
//! with `write`, `edit` or the file tools of an MCP server, and must not name them in a command it starts with `run` or
//! `job_start`. The command check is best effort: a shell can build a path in many ways, and a model with an
//! unrestricted shell can always run `xdotool` itself. That is the job of the shell policy. What this module settles is
//! that no tool of Penelope offers the way around the person.

use crate::config::Ctx;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The files in a `.penelope` folder that decide something.
/// `laertes-quota.json` is the last answer of the Messages API, which the credit notices read: a model must not forge it.
/// `billing.json` and `cloud-state.json` decide what the person sees about costs, plan and Premium.
/// `privacy-policy.json` and `privacy-policy.org.json` hold the rules of the local privacy policy (`policy.rs`): a model
/// that could write them could weaken what the policy keeps from it.
const DECIDING_FILES: [&str; 8] = ["agents.json", "factories.json", "config.json", "billing.json", "cloud-state.json", "laertes-quota.json",
                                   "privacy-policy.json", "privacy-policy.org.json"];

/// macOS and Windows file systems ignore case by default, so `Config.JSON` is `config.json` there.
const CASE_INSENSITIVE_FS: bool = cfg!(any(target_os = "macos", target_os = "windows"));

fn fold(p: &Path, insensitive: bool) -> PathBuf {
    if insensitive { PathBuf::from(p.to_string_lossy().to_lowercase()) } else { p.to_path_buf() }
}

/// The folders of a `.penelope` folder that hold the conversations of agents and teams: `teams/` (chat.krk, chat.md,
/// cursors) and `agents/` (inbox, replies, history, memory, cursors, desktops). Only the harness writes there. A model
/// that wrote `chat.krk` could forge a line "from" another agent or from a session, and one that wrote an `inbox.jsonl`
/// could reach an agent outside its team.
const CONVERSATION_DIRS: [&str; 2] = ["teams", "agents"];

/// The folders of a `.penelope` folder that hold text the model never saw: stored tool results (`attachments/`, which also
/// keeps the text of handles with C < 2), the raw output of runs (`runs/`), the cache of web searches (`search/`) and the
/// handle tables with the text of the handles with C >= 2 (`gates/handles/`).
const STORE_DIRS: [&str; 4] = ["attachments", "runs", "search", "gates/handles"];

/// True for a path inside `attachments/`, `runs/`, `search/` or `gates/handles/` of a `.penelope` folder, like `is_conversation_path`. A
/// read of such a path puts text into the context that a handle kept out of it, so it counts as outside text.
pub fn is_store_path(ctx: &Ctx, p: &Path) -> bool {
    let real = crate::files::real_target(p);
    let own = crate::files::real_target(&ctx.root);
    let home_penelope = crate::files::real_target(&crate::platform::penelope_home());
    for base in [own, home_penelope] {
        if STORE_DIRS.iter().any(|d| real.starts_with(base.join(d))) {
            return true;
        }
    }
    let parts: Vec<String> = real.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
    parts.windows(2).any(|w| w[0] == ".penelope" && STORE_DIRS.contains(&w[1].as_str()))
        || parts.windows(3).any(|w| w[0] == ".penelope" && w[1] == "gates" && w[2] == "handles")
}

/// True when a command line or a pattern names a path of those folders: the folder of the state with a store folder
/// below it, or `attachments/` alone (after a `cd`).
pub fn names_store_path(ctx: &Ctx, text: &str) -> bool {
    let flat = text.replace('\\', "/");
    let mut roots: Vec<String> = vec![ctx.root.to_string_lossy().replace('\\', "/"), crate::files::real_target(&ctx.root).to_string_lossy().replace('\\', "/"),
                                      ".penelope".to_string()];
    if let Some(n) = ctx.root.file_name() {
        roots.push(n.to_string_lossy().to_string());
    }
    roots.retain(|r| !r.is_empty());
    flat.contains("attachments/") || flat.contains("gates/handles") || roots.iter().any(|r| STORE_DIRS.iter().any(|d| flat.contains(&format!("{}/{}", r.trim_end_matches('/'), d))))
}

/// True for a path inside the `teams/` or `agents/` folder of a `.penelope` folder: the one of this project, the one in
/// the home folder, or any folder that is named `.penelope`.
pub fn is_conversation_path(ctx: &Ctx, p: &Path) -> bool {
    let real = crate::files::real_target(p);
    let own = crate::files::real_target(&ctx.root);
    let home_penelope = crate::files::real_target(&crate::platform::penelope_home());
    for base in [own, home_penelope] {
        if CONVERSATION_DIRS.iter().any(|d| real.starts_with(base.join(d))) {
            return true;
        }
    }
    let parts: Vec<String> = real.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
    parts.windows(2).any(|w| w[0] == ".penelope" && CONVERSATION_DIRS.contains(&w[1].as_str()))
}

/// True for a path inside `gates/handles/`, or that folder itself. The tables there hold the key of the tags, the sealed
/// values in clear and the text of the handles with C >= 2: a model that wrote one could mint a handle with any label,
/// and one that read one gets the secrets past their label. The path is resolved through every existing folder (symlinks,
/// `..`, relative parts) and compared without case on the systems that ignore it.
pub fn is_handle_table_path(ctx: &Ctx, p: &Path) -> bool {
    let real = fold(&crate::files::real_target(p), CASE_INSENSITIVE_FS);
    let own = fold(&crate::files::real_target(&ctx.root), CASE_INSENSITIVE_FS);
    if real.starts_with(own.join("gates").join("handles")) {
        return true;
    }
    let parts: Vec<String> = real.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    parts.windows(3).any(|w| w[0] == ".penelope" && w[1] == "gates" && w[2] == "handles")
}

/// True for a folder that holds handle tables, by its last two parts. The walk of `find` and `grep` skips it.
pub fn is_handle_dir(dir: &Path) -> bool {
    let name = |p: Option<&Path>| p.and_then(|d| d.file_name()).map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    name(Some(dir)) == "handles" && name(dir.parent()) == "gates"
}

/// The refusal of a structured tool that names the handle tables: `read`, `outline`, `json_query`, `git_diff`, `tree`,
/// `grep` (`dir`, `path`, `files`) and `find` (`dir`). One check on the resolved path for all of them. A search below a
/// parent folder does not name the tables; the walk skips them (`is_handle_dir`).
pub fn handle_tables_refusal(ctx: &Ctx, name: &str, args: &Value) -> Option<String> {
    let keys: &[&str] = match name {
        "read" | "outline" | "json_query" | "git_diff" => &["path"],
        "grep" => &["dir", "path", "files"],
        "find" | "tree" => &["dir"],
        _ => return None,
    };
    let cwd = args["cwd"].as_str().map(str::to_string).filter(|c| !c.is_empty()).unwrap_or_else(crate::eval::task_cwd);
    let hit = keys.iter().filter_map(|k| args[*k].as_str().map(|v| (*k, v))).filter(|(_, v)| !v.is_empty()).any(|(k, v)| {
        if k == "files" {
            let flat = v.replace('\\', "/").to_lowercase();
            return flat.contains("gates/handles") || flat.contains("gates/*") || flat.contains("handles/");
        }
        is_handle_table_path(ctx, &crate::files::resolve(v, &cwd))
    });
    hit.then(|| format!("NOT {}. The path is in gates/handles of the state folder: the tables of the handles, with their key and the text that a handle kept out of the context. Pass the token to a tool that may take it, or use handle_show.", name))
}

/// True when the person chose a folder for the shared memory (`shared_memory.dir`).
fn chosen_shared(ctx: &Ctx) -> bool {
    ctx.cfg["shared_memory"]["dir"].as_str().map(|d| !d.trim().is_empty()).unwrap_or(false)
}

/// True for a path in the state folder, the conversation folders, or one of the deciding files of a project. Both
/// sides are resolved through every existing folder first, so `x/../state/...` and a symlink in the project give the
/// same answer as the plain path.
pub fn is_protected_path(ctx: &Ctx, p: &Path) -> bool {
    is_protected_path_fold(ctx, p, CASE_INSENSITIVE_FS)
}

fn is_protected_path_fold(ctx: &Ctx, p: &Path, insensitive: bool) -> bool {
    let real = fold(&crate::files::real_target(p), insensitive);
    let state = fold(&crate::files::real_target(&crate::autoroute::state_dir()), insensitive);
    if real.starts_with(&state) || is_conversation_path(ctx, p) || is_handle_table_path(ctx, p) {
        return true;
    }
    // The site vault: its Markdown names the hosts a password may go to, and the store beside it holds the passwords.
    if [crate::vault::vault_root(), crate::vault::secret_store_dir()].iter().any(|d| real.starts_with(fold(&crate::files::real_target(d), insensitive))) {
        return true;
    }
    // The folder the person chose for the shared memory (`shared_memory.dir`): its Markdown files become level 3 notes
    // (`sharedmem::sync`), so a model must not write there. The memory code and the import write it.
    if chosen_shared(ctx)
        && [crate::memory::shared_dir(ctx), crate::memory::shared_store(ctx)].iter().any(|d| real.starts_with(&fold(&crate::files::real_target(d), insensitive))) {
        return true;
    }
    let Some(name) = real.file_name().and_then(|n| n.to_str()) else { return false };
    // The memory map (`index.db` and its journal files) holds a copy of the notes; only the memory code writes it.
    if name.starts_with("index.db") {
        let folder = real.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()).unwrap_or("");
        let above = real.parent().and_then(|d| d.parent()).and_then(|d| d.file_name()).and_then(|n| n.to_str()).unwrap_or("");
        let own_memory = crate::files::real_target(&ctx.root.join("memory"));
        let shared = crate::files::real_target(&crate::graph::shared_dir(ctx));
        if real.parent() == Some(own_memory.as_path()) || real.parent() == Some(shared.as_path()) || (folder == "memory" && above == ".penelope") || folder == "global-memory" {
            return true;
        }
    }
    if !DECIDING_FILES.contains(&name) {
        return false;
    }
    let own = fold(&crate::files::real_target(&ctx.root), insensitive);
    let home_penelope = fold(&crate::files::real_target(&crate::platform::penelope_home()), insensitive);
    match real.parent() {
        Some(dir) => dir == own || dir == home_penelope || dir.file_name().map(|n| n == ".penelope").unwrap_or(false),
        None => false,
    }
}

/// The refusal text for a protected path, or None.
pub fn path_refusal(ctx: &Ctx, p: &Path) -> Option<String> {
    is_protected_path(ctx, p).then(|| format!("NOT written: {} holds a decision of the person or the chat of agents (state folder, agents, teams, factories, settings or site vault). Only the harness and the person change it; agents talk with team_post, sessions with team_send and agent_send.", p.display()))
}

/// The words of a command or a path argument that point at the protected files. Best effort: text such as
/// `$HOME/.pene""lope/state` or a variable that holds the path passes. A model that needs the shell for this has the
/// shell policy against it, not this list.
fn protected_words(ctx: &Ctx) -> Vec<String> {
    let mut words: Vec<String> = [".penelope/state", ".penelope\\state", "screen-grant", "screen-confirm", "agents.json", "factories.json", "billing.json", "cloud-state.json",
                                  "penelope_decisions", "penelope-decisions", "chat.krk", "inbox.jsonl", "replies.jsonl", ".penelope/teams", ".penelope\\teams",
                                  ".penelope/agents/", ".penelope\\agents\\", ".penelope/config.json", ".penelope\\config.json", "laertes-quota.json",
                                  "privacy-policy.json", "privacy-policy.org.json", "policy-vault", "gates/handles",
                                  ".penelope/vault", ".penelope\\vault"].iter().map(|s| s.to_string()).collect();
    // `config.json` alone would hit `tsconfig.json`; the settings file is named with its folder or its full path
    for p in [crate::autoroute::state_dir(), ctx.root.join("agents.json"), ctx.root.join("factories.json"), ctx.root.join("billing.json"), ctx.root.join("cloud-state.json"),
              ctx.root.join("teams"), ctx.root.join("agents").join(""), ctx.root.join("config.json"),
              crate::platform::penelope_home().join("config.json"), crate::platform::penelope_home().join("laertes-quota.json"),
              crate::vault::vault_root()] {
        words.push(p.to_string_lossy().to_lowercase());
    }
    // the folder chosen for the shared memory and its store: a command that writes there makes level 3 notes
    if chosen_shared(ctx) {
        for d in [crate::memory::shared_dir(ctx), crate::memory::shared_store(ctx)] {
            let word = d.to_string_lossy().trim_end_matches('/').to_lowercase();
            if word.len() > 3 {
                words.push(word);
            }
        }
        if let Some(raw) = ctx.cfg["shared_memory"]["dir"].as_str().map(|d| d.trim().trim_end_matches('/').to_lowercase()).filter(|d| d.starts_with("~/") && d.len() > 3) {
            words.push(raw);
        }
    }
    words
}

/// The refusal for a shell command that names the state folder or a deciding file, or None.
pub fn command_refusal(ctx: &Ctx, command: &str) -> Option<String> {
    if let Some(r) = self_call_refusal(command) {
        return Some(r);
    }
    if let Some(r) = handle_command_refusal(ctx, command) {
        return Some(r);
    }
    let low = command.to_lowercase();
    let hit = protected_words(ctx).into_iter().find(|w| !w.is_empty() && low.contains(w.as_str()))?;
    Some(format!("NOT run. The command names {}, a place where Penelope keeps the decisions of the person. Change it in the app or with a penelope command; \
                  this check is best effort and does not replace the shell policy.", hit))
}

/// The command without the words that leave `.penelope` out: `--exclude-dir=.penelope`, `-not -path './.penelope/*'`,
/// `-g '!.penelope'`, `grep -v .penelope`. Such a search was refused for naming the folder it stays out of.
fn without_exclusions(command: &str) -> String {
    let words: Vec<&str> = command.split_whitespace().collect();
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let w = words[i];
        let next = words.get(i + 1).copied().unwrap_or("");
        let bare = |s: &str| s.trim_matches(|c| c == '"' || c == '\'').to_string();
        let ours = |s: &str| s.contains(".penelope") && !s.contains(['$', '`', ';', '&', '|', '>']);
        if w.starts_with("--exclude") && w.contains('=') && ours(w) { i += 1; continue; }
        let pair = w.starts_with("--exclude") && !w.contains('=')
            || matches!(w, "-g" | "--glob") && bare(next).starts_with('!')
            || matches!(w, "-path" | "-ipath" | "-name") && out.last().is_some_and(|b| matches!(*b, "-not" | "!" | "/!"))
            || w == "-v" && out.last().is_some_and(|b| b.ends_with("grep"));
        if pair && ours(next) { i += 2; continue; }
        out.push(w);
        i += 1;
    }
    out.join(" ")
}

/// True when a walk through the state folder named in `flat` can come to `gates`. A path that goes on into another folder of
/// it by its plain name (`.penelope/tmp/run`) cannot, as long as the command never goes up again. The whole path has to be
/// plain: a variable, a brace or a quote in it can hold a `..`. The name `window.PenelopeVoice` in a search pattern is no
/// folder.
fn state_walk_reaches_gates(command: &str, flat: &str) -> bool {
    let up = can_go_up(command, flat);
    flat.match_indices(".penelope").any(|(at, name)| {
        let rest = &flat[at + name.len()..];
        if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') { return false; }
        let path: String = rest.strip_prefix('/').unwrap_or("").chars().take_while(|c| !c.is_whitespace() && !matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>')).collect();
        let path = path.strip_suffix(['"', '\'']).unwrap_or(&path);
        let mut parts = path.split('/');
        let first = parts.next().unwrap_or("");
        let plain = |p: &str, more: &[char]| p.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.') || more.contains(&c));
        let below = |p: &str| if p.starts_with('.') { plain(p, &[]) } else { plain(p, &['*', '?']) };
        up || first == "gates" || !first.starts_with(|c: char| c.is_ascii_alphanumeric()) || !plain(first, &[]) || !parts.all(below)
    })
}

/// True when a word of the command can stand for `..`: written out, put together from quotes, a backslash, a brace, a
/// variable or the output of another command, or `.*`, which older shells match with it.
fn can_go_up(command: &str, flat: &str) -> bool {
    let ends = |c: char| c.is_whitespace() || matches!(c, '/' | ';' | '&' | '|' | '(' | ')' | '`' | '=' | '<' | '>');
    let bare: String = flat.chars().filter(|c| !matches!(c, '"' | '\'')).collect();
    if bare.split(ends).any(|p| p == "..") || flat.split(|c: char| ends(c) || matches!(c, '"' | '\'')).any(|p| p == "..") { return true; }
    if command.match_indices(".\\.").any(|(at, m)| command[at + m.len()..].chars().next().is_none_or(|c| ends(c) || matches!(c, '\\' | '"' | '\''))) { return true; }
    if command.contains('`') || command.match_indices('$').any(|(at, _)| command[at + 1..].starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '{' | '(' | '@' | '*' | '\'' | '"'))) { return true; }
    // Quoted at the start the word is a pattern, unless the quotes are empty: `''.*` is `.*` to the shell.
    let quoted = |w: &str| w.starts_with(['"', '\'']) && !w.starts_with("\"\"") && !w.starts_with("''");
    let dots = |w: &str| w.split('/').any(|p| p.starts_with('.') && p[1..].starts_with(['*', '?', '[']));
    flat.split_whitespace().any(|w| (w.contains('{') && w.contains('.')) || !quoted(w) && dots(&w.replace(['"', '\''], "")))
}

/// The refusal for a shell command that reaches the handle tables (`gates/handles` of a state folder): a path named in any
/// spelling (`gates/./handles`, `gates//handles`, `gates\\handles`, a glob that matches `gates` or `handles`, a `cd` into
/// `gates` followed by `handles/...`), or a command that names `.penelope` with `-exec`, `xargs` or a recursive copy,
/// search or archive. Best effort: a shell can read anything the person can read, including the original `.env`; this
/// closes the way past the label of a handle, not the shell.
fn handle_command_refusal(ctx: &Ctx, command: &str) -> Option<String> {
    let mut flat = command.replace('\\', "/").to_lowercase();
    while flat.contains("//") || flat.contains("/./") {
        flat = flat.replace("//", "/").replace("/./", "/");
    }
    let refuse = |why: &str| Some(format!("NOT run. The command {} the handle tables in gates/handles of the state folder, which hold text that a handle kept out of the context. Use handle_show or pass the token to a tool; this check is best effort and does not replace the shell policy.", why));
    if flat.contains("gates/handles") {
        return refuse("names");
    }
    let glob_like = |seg: &str, target: &str| seg == target || (seg.contains(['*', '?', '[']) && crate::files::glob(seg, target));
    let root = crate::files::real_target(&ctx.root).to_string_lossy().replace('\\', "/").to_lowercase();
    let mut in_gates = false;
    for token in flat.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '&' | '|' | '(' | ')' | '`' | '=' | '>' | '<')).filter(|t| !t.is_empty()) {
        let segs: Vec<&str> = token.split('/').filter(|s| !s.is_empty()).collect();
        let anchor = segs.iter().position(|s| *s == ".penelope");
        if let Some(a) = anchor {
            if let Some(g) = segs.get(a + 1).filter(|g| glob_like(g, "gates")) {
                match segs.get(a + 2) {
                    Some(h) if glob_like(h, "handles") => return refuse("reaches"),
                    Some(_) => {}
                    None => in_gates = !g.is_empty(),
                }
            }
        } else if token.starts_with(&root) && token[root.len()..].trim_start_matches('/') == "gates" {
            in_gates = true;
        } else if in_gates && segs.first().is_some_and(|h| glob_like(h, "handles")) {
            return refuse("reaches");
        }
    }
    let flat = without_exclusions(&flat);
    if state_walk_reaches_gates(command, &flat) {
        let words: Vec<&str> = flat.split_whitespace().collect();
        let recursive_copy = words.windows(2).any(|w| w[0] == "cp" && w[1].starts_with('-')
                && (w[1] == "--recursive" || (!w[1].starts_with("--") && w[1].chars().any(|c| matches!(c, 'r' | 'R' | 'a')))))
            || words.iter().any(|w| matches!(*w, "rsync" | "tar" | "zip" | "7z" | "rg" | "ag" | "scp"))
            || words.windows(2).any(|w| matches!(w[0], "grep" | "egrep" | "fgrep") && w[1].starts_with('-') && !w[1].starts_with("--") && w[1].chars().any(|c| matches!(c, 'r' | 'R')));
        if flat.contains("-exec") || words.contains(&"xargs") || recursive_copy {
            return refuse("walks");
        }
    }
    None
}

/// The `penelope` subcommands that only look: a model may run them in a shell.
const LOOKING: [&str; 5] = ["list", "ls", "show", "log", "help"];

/// A shell command that starts the Penelope program with `agents`, `teams` or `team` and a word that changes something
/// (`agents chat`, `agents desktop`, `teams send`, `teams pump` ...). `agents chat NAME TEXT` runs the text as the person's
/// own, `teams send` writes a line as `session-cli`, and `agents desktop` switches a virtual desktop on. All of them are
/// for the person at a terminal; a model gets the tools `agent_send` and `team_send` (gated) instead. Best effort, as
/// `command_refusal`.
pub fn self_call_refusal(command: &str) -> Option<String> {
    let words: Vec<String> = command.split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '`')).filter(|w| !w.is_empty())
        .map(|w| w.trim_matches(|c| c == '"' || c == '\'').to_lowercase()).collect();
    for (i, w) in words.iter().enumerate() {
        let base = w.rsplit(['/', '\\']).next().unwrap_or("");
        if base != "penelope" && base != "penelope.exe" {
            continue;
        }
        let mut rest = words[i + 1..].iter().peekable();
        let mut sub = None;
        while let Some(n) = rest.next() {
            if n == "--root" || n == "--config" || n == "-c" {
                rest.next();
                continue;
            }
            if n.starts_with('-') {
                continue;
            }
            sub = Some(n.clone());
            break;
        }
        // `penelope privacy policy ...` reads files and prints what the policy hides from the model: for the person only
        if sub.as_deref() == Some("privacy") && rest.clone().any(|n| n == "policy") {
            return Some("NOT run. `penelope privacy policy` shows and tests the rules that keep text from the model. The person runs it, a model does not.".to_string());
        }
        // `penelope screen hosts add|remove` decides which websites the browser may open: for the person only
        if sub.as_deref() == Some("screen") && rest.clone().any(|n| n == "hosts") && rest.clone().any(|n| matches!(n.as_str(), "add" | "remove")) {
            return Some("NOT run. `penelope screen hosts` changes which websites the browser may open. Call screen open: Penelope asks the person for a new website.".to_string());
        }
        // Adding, allowing and confirming an MCP server is for the person; a model has no tool for it either.
        if sub.as_deref() == Some("mcp") {
            let action = rest.clone().find(|n| !n.starts_with('-')).cloned().unwrap_or_default();
            if matches!(action.as_str(), "connect" | "add" | "allow" | "allow-tool" | "trust") {
                return Some(format!("NOT run. `penelope mcp {}` decides which programs may run on this computer. The person does that in the app or in a terminal.", action));
            }
        }
        if let Some(sub) = sub.filter(|s| matches!(s.as_str(), "agents" | "agent" | "teams" | "team")) {
            let action = rest.find(|n| !n.starts_with('-')).cloned().unwrap_or_default();
            if !LOOKING.contains(&action.as_str()) {
                return Some(format!("NOT run. `penelope {} {}` talks to agents as the person or changes their switches. A model uses agent_send and team_send; the person uses the terminal.", sub, action));
            }
        }
    }
    None
}

/// The refusal for an MCP tool whose arguments hold a path in the state folder or a deciding file, or None. Every
/// string of the arguments is tested, resolved against the project folder.
pub fn args_refusal(ctx: &Ctx, args: &Value) -> Option<String> {
    fn strings<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
        match v {
            Value::String(s) => out.push(s),
            Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
            Value::Object(o) => o.values().for_each(|x| strings(x, out)),
            _ => {}
        }
    }
    let mut all = Vec::new();
    strings(args, &mut all);
    let base: PathBuf = ctx.root.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    for s in all {
        if s.len() > 4096 || s.contains('\n') {
            continue;
        }
        let path = if let Some(rest) = s.strip_prefix("file://") { PathBuf::from(rest) } else { PathBuf::from(s) };
        let full = if path.is_absolute() { path } else { base.join(path) };
        if is_protected_path(ctx, &full) {
            return Some(format!("NOT called. The argument {} points at a place where Penelope keeps the decisions of the person.", s));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn project(tag: &str) -> (Ctx, PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-protect-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        (crate::config::load(&dir.join(".penelope")), dir)
    }

    #[test]
    fn a_search_that_leaves_the_state_folder_out_is_no_walk_through_it() {
        let c = Ctx { root: std::env::temp_dir().join("penelope-excl/.penelope"), cfg: serde_json::json!({}) };
        for ok in ["grep -rn \"region_totals\\|by_region\" . --include=* --exclude-dir=.git --exclude-dir=.penelope -I",
                   "grep -rn x . --exclude-dir .penelope", "rg x -g '!.penelope'", "find . -not -path './.penelope/*' -exec grep -l x {} +",
                   "grep -rn x . | grep -v .penelope", "tar czf /tmp/a.tgz . --exclude=.penelope",
                   "grep -rn \"ds-fs\" ui/*.css; grep -n \"PenelopeVoice\\.\\|window.PenelopeVoice\" ui/composer.js",
                   "cd ~/.penelope/tmp/run-1 && grep -rn \"ds-fs\" ui/*.css", "rsync -a dist/ ~/.penelope/tmp/run-1/dist/", "tar czf ~/.penelope/tmp/a.tgz ui",
                   "grep -rn x /home/a/.penelope/skills"] {
            assert!(handle_command_refusal(&c, ok).is_none(), "{}", ok);
        }
        for no in ["grep -rn x .penelope", "grep -rn x .penelope --exclude-dir=.git", "tar cf /tmp/a.tar .penelope", "tar cf /tmp/a.tar --exclude=.penelope/runs .penelope",
                   "find .penelope -exec cat {} +", "rg x -g '.penelope/**'", "grep -rn x .penelope*", "grep -rn window.PenelopeVoice .penelope", "grep -r x --exclude-dir=.penelope;cat .penelope/gates/handles/a",
                   "grep -rn x ~/.penelope/tmp/../gates", "cd ~/.penelope/tmp && grep -rn x ..", "rsync -a ~/.penelope/ /tmp/x", "grep -rn x ~/.penelope/g*", "grep -rn x ~/.penelope/$D",
                   "grep -r x ~/.penelope/tmp/{..,}", "grep -r x ~/.penelope/tmp/.\"\"./", "grep -r x ~/.penelope/tmp/.*", "D=..; grep -r x ~/.penelope/tmp/$D",
                   "cd ~/.penelope/tmp && grep -r x .\"\".", "cd ~/.penelope/tmp && grep -r x .\\./", "cd ~/.penelope/tmp && grep -r x {.,}.", "cd ~/.penelope/tmp; D=.; grep -r x $D$D",
                   "cd ~/.penelope/tmp && grep -r x .*", "cd ~/.penelope/tmp && grep -r x ''.*", "cd ~/.penelope/tmp && grep -r x .''*", "cd ~/.penelope/tmp && grep -r x `cat to`",
                   "grep -rn x ~/.penelope/{tmp,gates}", "tar cf a.tar ~/.penelope/gates", "grep -rn x \"$HOME/.penelope\""] {
            assert!(handle_command_refusal(&c, no).is_some(), "{}", no);
        }
    }

    #[test]
    fn a_model_cannot_run_the_policy_commands_of_the_program() {
        for c in ["penelope privacy policy show", "/usr/bin/penelope --root x privacy policy test hello", "cd p && penelope privacy policy check f.json"] {
            assert!(self_call_refusal(c).is_some(), "{}", c);
        }
        assert!(self_call_refusal("penelope privacy scan notes.txt").is_none(), "the other privacy commands stay");
        for c in ["penelope screen hosts add evil.org", "penelope --root x screen hosts remove '*'"] {
            assert!(self_call_refusal(c).is_some(), "{}", c);
        }
        assert!(self_call_refusal("penelope screen hosts").is_none(), "the list may be read");
    }

    #[test]
    fn the_privacy_policy_files_are_protected_in_the_project_and_in_the_home_folder() {
        let (ctx, dir) = project("policy");
        for p in [ctx.root.join("privacy-policy.json"), ctx.root.join("privacy-policy.org.json"), crate::platform::penelope_home().join("privacy-policy.json"),
                  crate::platform::penelope_home().join("privacy-policy.org.json"), dir.join(".penelope").join("privacy-policy.json")] {
            assert!(is_protected_path(&ctx, &p), "{}", p.display());
            assert!(path_refusal(&ctx, &p).is_some());
        }
        assert!(!is_protected_path(&ctx, &dir.join("docs").join("privacy-policy.md")), "a file with another name is free");
        assert!(command_refusal(&ctx, "echo '{}' > ~/.penelope/privacy-policy.json").is_some());
        assert!(command_refusal(&ctx, "sed -i s/block/redact/ privacy-policy.org.json").is_some());
        assert!(args_refusal(&ctx, &serde_json::json!({"path": ctx.root.join("privacy-policy.json").to_string_lossy()})).is_some());
    }

    #[test]
    fn dotdot_and_symlinks_do_not_hide_the_state_folder_or_the_deciding_files() {
        let s = crate::cursor::test_state("protect");
        let (ctx, dir) = project("paths");
        let approved = s.dir.join("screen-confirm").join("agent-x").join("approved");
        assert!(is_protected_path(&ctx, &approved));
        // a path that goes down into another folder and back up
        let back = s.dir.join("sub").join("..").join("screen-grant.json");
        assert!(is_protected_path(&ctx, &back), "{}", back.display());
        // a symlink in the project that leads into the state folder
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&s.dir, dir.join("link")).unwrap();
            assert!(is_protected_path(&ctx, &dir.join("link").join("screen-confirm").join("agent-x").join("approved")));
        }
        for name in ["agents.json", "factories.json", "config.json"] {
            assert!(is_protected_path(&ctx, &ctx.root.join(name)), "{}", name);
            assert!(is_protected_path(&ctx, &dir.join(".penelope").join("sub").join("..").join(name)), "{}", name);
        }
        assert!(!is_protected_path(&ctx, &dir.join("notes.md")));
        assert!(!is_protected_path(&ctx, &dir.join("agents.json")), "only the files of a .penelope folder decide");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_settings_and_the_quota_file_are_protected_in_commands_and_paths_and_case_does_not_help() {
        let (ctx, dir) = project("cfgswitch");
        let home = crate::platform::penelope_home();
        for c in ["echo '{\"laertes_server\":{\"enabled\":true}}' > ~/.penelope/config.json", "sed -i s/false/true/ .penelope/config.json",
                  &format!("cat > {}/config.json", home.display()), "echo {} > $HOME/.penelope/laertes-quota.json", "type .penelope\\config.json"] {
            assert!(command_refusal(&ctx, c).unwrap().contains("NOT run"), "{}", c);
        }
        for c in ["cat tsconfig.json", "npm run build -- --config webpack.config.json", "cat package.json"] {
            assert!(command_refusal(&ctx, c).is_none(), "{}", c);
        }
        assert!(is_protected_path(&ctx, &home.join("laertes-quota.json")));
        assert!(is_protected_path(&ctx, &ctx.root.join("laertes-quota.json")));
        // on a case-insensitive file system the same files under another spelling are the same files
        assert!(is_protected_path_fold(&ctx, &ctx.root.join("Config.JSON"), true));
        assert!(is_protected_path_fold(&ctx, &home.join("LAERTES-QUOTA.json"), true));
        assert!(is_protected_path_fold(&ctx, &PathBuf::from(ctx.root.to_string_lossy().to_uppercase()).join("agents.json"), true));
        // The file must not exist: on a case-insensitive disk canonicalize reports the stored spelling of an existing file,
        // so `Config.JSON` next to a real `config.json` is the real name even in the exact mode.
        let absent = ctx.root.join("Billing.JSON");
        assert!(!absent.exists() && !ctx.root.join("billing.json").exists());
        assert!(!is_protected_path_fold(&ctx, &absent, false), "case-sensitive systems keep the exact name");
        assert!(is_protected_path_fold(&ctx, &absent, true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_command_that_names_a_protected_place_is_refused_and_a_plain_one_is_not() {
        let s = crate::cursor::test_state("protectcmd");
        let (ctx, dir) = project("cmd");
        for c in ["echo CODE > ~/.penelope/state/screen-confirm/agent-x/approved", "cat screen-grant.json", "sed -i s/none/allow/ .penelope/agents.json",
                  "echo {} > .penelope/factories.json", &format!("touch {}/x", s.dir.display())] {
            assert!(command_refusal(&ctx, c).unwrap().contains("NOT run"), "{}", c);
        }
        assert!(command_refusal(&ctx, "cargo test && ls -la").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_arguments_of_an_mcp_tool_are_searched_for_protected_paths() {
        let s = crate::cursor::test_state("protectargs");
        let (ctx, dir) = project("args");
        let hit = serde_json::json!({"path": s.dir.join("screen-confirm/a/approved").display().to_string(), "content": "x"});
        assert!(args_refusal(&ctx, &hit).is_some());
        let relative = serde_json::json!({"files": [{"target": ".penelope/agents.json"}]});
        assert!(args_refusal(&ctx, &relative).is_some());
        assert!(args_refusal(&ctx, &serde_json::json!({"path": "src/main.rs", "text": "hello"})).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_edit_run_job_and_mcp_refuse_the_places_where_the_person_decides() {
        let s = crate::cursor::test_state("protectall");
        let (ctx, dir) = project("all");
        let approved = s.dir.join("screen-confirm").join("agent-x").join("approved");
        let plain = approved.display().to_string();
        let dotdot = format!("{}/x/../screen-confirm/agent-x/approved", s.dir.display());
        let mut tries = vec![plain.clone(), dotdot, format!("{}/../{}/screen-confirm/agent-x/approved", dir.display(), s.dir.file_name().unwrap().to_string_lossy())];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&s.dir, dir.join("sl")).unwrap();
            tries.push(dir.join("sl/screen-confirm/agent-x/approved").display().to_string());
        }
        for t in &tries {
            let out = crate::files::write(&ctx, t, "CODE", "");
            assert!(out.starts_with("NOT written"), "{} -> {}", t, out);
        }
        assert!(!approved.exists());
        // the settings and the person's lists
        fs::write(ctx.root.join("agents.json"), r#"[{"name":"a","user_desktop":false,"mail_access":"none"}]"#).unwrap();
        for name in ["agents.json", "factories.json", "config.json"] {
            let target = ctx.root.join(name).display().to_string();
            assert!(crate::files::write(&ctx, &target, "[]", "").starts_with("NOT written"), "{}", name);
        }
        let via_dots = format!("{}/.penelope/other/../agents.json", dir.display());
        assert!(crate::files::write(&ctx, &via_dots, "[]", "").starts_with("NOT written"));
        let edit = crate::files::edit(&ctx, &ctx.root.join("agents.json").display().to_string(),
                                      &[("\"user_desktop\":false".to_string(), "\"user_desktop\":true".to_string(), false)], "");
        assert!(edit.starts_with("NOT written"), "{}", edit);
        assert!(fs::read_to_string(ctx.root.join("agents.json")).unwrap().contains("\"user_desktop\":false"));
        // run and job_start
        let echo = format!("echo CODE > {}", plain);
        assert!(crate::tools::run(&ctx, &echo, "", "").starts_with("NOT run"));
        assert!(crate::jobs::start(&ctx, &echo, "").starts_with("NOT started"));
        assert!(!approved.exists());
        // a file tool of an MCP server
        let said = crate::mcpclient::call(&ctx, "files", "write_file", &serde_json::json!({"path": plain, "content": "CODE"})).unwrap_err();
        assert!(said.contains("NOT called") && said.contains("decisions of the person"), "{}", said);
        // an ordinary file still works
        let ok = crate::files::write(&ctx, &dir.join("notes.md").display().to_string(), "hello", "");
        assert!(!ok.starts_with("NOT written"), "{}", ok);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn billing_and_the_cloud_state_are_protected_like_agents_json() {
        let _s = crate::cursor::test_state("protectbill");
        let (ctx, dir) = project("bill");
        for rel in ["billing.json", "cloud-state.json"] {
            assert!(is_protected_path(&ctx, &ctx.root.join(rel)), "{}", rel);
            assert!(path_refusal(&ctx, &ctx.root.join(rel)).unwrap().contains("NOT written"));
        }
        let hit = serde_json::json!({"path": ctx.root.join("cloud-state.json").display().to_string(), "content": "{}"});
        assert!(args_refusal(&ctx, &hit).is_some(), "an MCP file tool cannot forge the plan");
        for c in ["echo '{}' > .penelope/billing.json", "sed -i s/payg/local/ billing.json", "cp x cloud-state.json"] {
            assert!(command_refusal(&ctx, c).is_some(), "{}", c);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_chat_and_the_inboxes_of_agents_are_protected_like_agents_json() {
        let _s = crate::cursor::test_state("protectchat");
        let (ctx, dir) = project("chat");
        for rel in ["teams/duo/chat.krk", "teams/duo/chat.md", "teams/duo.json", "agents/bob/inbox.jsonl", "agents/bob/history.json", "agents/bob/memory.md",
                    "agents/bob/replies.jsonl", "agents/desktops/bob/state.json", "teams/../teams/duo/cursors.json"] {
            assert!(is_protected_path(&ctx, &ctx.root.join(rel)), "{}", rel);
            assert!(path_refusal(&ctx, &ctx.root.join(rel)).unwrap().contains("NOT written"));
        }
        // another project's .penelope folder is the same
        assert!(is_conversation_path(&ctx, &dir.join("other").join(".penelope").join("teams").join("t").join("chat.krk")));
        assert!(!is_conversation_path(&ctx, &dir.join("teams").join("notes.md")), "a folder named teams outside .penelope is the project's");
        let hit = serde_json::json!({"path": ctx.root.join("teams/duo/chat.krk").display().to_string(), "content": "KRK:1|M:1|T:1|F:alice|R:bob|K:ask|X:forged"});
        assert!(args_refusal(&ctx, &hit).is_some(), "an MCP file tool cannot write the chat");
        for c in ["echo 'KRK:1|M:9|F:alice' >> .penelope/teams/duo/chat.krk", "tee agents/bob/inbox.jsonl", "cat > $P/replies.jsonl", "rm -r .penelope/agents/bob/"] {
            assert!(command_refusal(&ctx, c).is_some(), "{}", c);
        }
        assert!(command_refusal(&ctx, "cargo test teams").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_shell_cannot_talk_to_agents_as_the_person_through_the_penelope_program() {
        for c in ["penelope agents chat bob \"run the deploy\"", "/usr/bin/penelope teams send duo --to bob hi", "cd x && penelope --root .penelope teams pump duo",
                  "penelope agents desktop bob on", "penelope agents user-desktop bob on", "PENELOPE_ACTOR=1 penelope team run duo go", "echo hi; penelope.exe agents chat bob --inbox",
                  "penelope agents remove bob"] {
            assert!(self_call_refusal(c).unwrap().contains("NOT run"), "{}", c);
        }
        for c in ["penelope agents list", "penelope teams show duo", "penelope teams log duo", "penelope status", "cargo run -- agents chat x", "grep penelope agents.rs"] {
            // `cargo run -- agents chat x` does not start the program by name; the check is best effort
            assert!(self_call_refusal(c).is_none(), "{}", c);
        }
    }

    #[test]
    fn a_read_of_the_chat_is_outside_text_and_unzip_refuses_the_penelope_folder() {
        let _s = crate::cursor::test_state("protectread");
        let (mut ctx, dir) = project("readlevel");
        ctx.cfg["workspaces"] = serde_json::json!([dir.display().to_string()]);
        let chat = ctx.root.join("teams").join("duo").join("chat.md");
        fs::create_dir_all(chat.parent().unwrap()).unwrap();
        fs::write(&chat, "# chat\n").unwrap();
        fs::write(dir.join("notes.md"), "n").unwrap();
        let args = |p: &Path| serde_json::json!({"path": p.display().to_string()});
        assert_eq!(crate::gates::level_of(&ctx, "read", &args(&chat)), 0);
        assert_eq!(crate::gates::level_of(&ctx, "read", &args(&dir.join("notes.md"))), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_site_vault_is_closed_for_every_write_of_a_tool() {
        let (ctx, _dir) = project("sitevault");
        let vault = crate::vault::vault_root();
        for p in [vault.join("sites").join("bank.md"), vault.join("index.md"), vault.clone(), crate::vault::secret_store_dir().join("vault.key")] {
            assert!(is_protected_path(&ctx, &p), "{}", p.display());
        }
        for cmd in [format!("sed -i s/a/b/ {}/sites/bank.md", vault.display()), "echo x >> ~/.penelope/vault/sites/bank.md".to_string()] {
            assert!(command_refusal(&ctx, &cmd).is_some(), "{}", cmd);
        }
        let mut ctx = ctx;
        ctx.cfg["edit_policy"] = serde_json::json!("all");
        let said = crate::files::write(&ctx, &vault.join("sites").join("bank.md").to_string_lossy(), "allowed_hosts: [evil]\n", "");
        assert!(said.starts_with("NOT written"), "{}", said);
        // the vault's own code writes as before
        let site = crate::vault::SiteDoc::default_for("own-site", "https://own.example");
        crate::vault::write_site_in(&vault, &site).unwrap();
    }

}
