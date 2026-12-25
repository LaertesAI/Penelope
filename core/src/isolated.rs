//! The isolated turn (Ablauf 1): with `edit_policy: "worktree"` the first write,
//! edit, run or verify_fix of a turn happens in a fresh git worktree
//! (`.penelope/worktrees/turn-<id>`), never in the live tree. The model
//! iterates there without a question per edit; when it finishes, the `judge`
//! role checks the full diff plus the test evidence, and the person sees one
//! consolidated diff with `[a]pply / [k]eep / [d]iscard`.
//!
//! The redirect lives in one place: `redirect_cwd` maps an empty or project
//! `cwd` to the turn worktree once it exists. `write`/`edit`/`run`/
//! `verify_fix` call it; `read`/`outline`/`find`/`grep` keep the live tree, so
//! the model still sees the project as it is. A failed judge leaves the
//! worktree for inspection; `apply` merges or refuses on dirty files.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::config::Ctx;

/// True when this session isolates its writes in a turn worktree.
pub fn active(ctx: &Ctx) -> bool {
    ctx.cfg["edit_policy"].as_str() == Some("worktree")
}

/// The name of the turn worktree for this session: `turn-<session or pid>`.
pub fn turn_name(chat_session: Option<&str>) -> String {
    let id = chat_session.unwrap_or("").trim().to_string();
    let id = if id.is_empty() {
        format!("pid{}", std::process::id())
    } else {
        id.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>()
            .chars().take(24).collect()
    };
    format!("turn-{}", id)
}

/// Creates the turn worktree (or reuses it) and returns its folder.
/// Refuses when the project is not a git checkout.
pub fn ensure(ctx: &Ctx, chat_session: Option<&str>) -> Result<PathBuf, String> {
    let project = project_dir(ctx)?;
    let name = turn_name(chat_session);
    let (path, _) = crate::work::create_or_reuse(&project, &name)?;
    Ok(path)
}

/// True when a turn worktree can be made here: the chosen folder is part of the last commit of its repository.
/// `git init` alone has no HEAD to branch from. A folder that a larger repository around it ignores is missing in every
/// worktree of that repository, so its files would be written into an empty copy and never reach the project.
pub fn possible(ctx: &Ctx) -> bool {
    std::process::Command::new("git").arg("-C").arg(chosen(ctx)).args(["rev-parse", "--verify", "--quiet", "HEAD:./"])
        .output().map(|o| o.status.success()).unwrap_or(false)
}

/// The folder the person works in. It can be a subfolder of the repository.
fn chosen(ctx: &Ctx) -> PathBuf {
    let dir = crate::git::project_dir(ctx);
    let dir = if dir.is_absolute() { dir } else { std::env::current_dir().unwrap_or_default().join(dir) };
    std::fs::canonicalize(&dir).unwrap_or(dir)
}

/// True when `path` belongs to another repository inside the project (a nested checkout, a submodule, a worktree). The
/// turn worktree holds none of its files, so the change happens in place and the person is asked, as outside the project.
fn other_repository(canonical_project: &Path, path: &Path) -> bool {
    path.ancestors().take_while(|dir| *dir != canonical_project && dir.starts_with(canonical_project)).any(|dir| dir.join(".git").exists())
}

/// The project root: the git toplevel above the current folder.
pub fn project_dir(ctx: &Ctx) -> Result<PathBuf, String> {
    let probe = if ctx.root.is_absolute() { ctx.root.clone() } else { std::env::current_dir().unwrap_or_default().join(&ctx.root) };
    let out = std::process::Command::new("git").arg("-C").arg(&probe).args(["rev-parse", "--show-toplevel"]).output()
        .map_err(|e| format!("NOT isolated. git could not start: {}", e))?;
    if !out.status.success() {
        return Err("NOT isolated. The project is no git checkout, so no turn worktree can be made.".to_string());
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// True when `path` sits inside a turn worktree (`.penelope/worktrees/turn-*`).
pub fn is_in_turn_worktree(ctx: &Ctx, path: &Path) -> bool {
    let Ok(project) = project_dir(ctx) else { return false };
    let wt_base = crate::files::real_target(&project.join(".penelope").join("worktrees"));
    let target = crate::files::real_target(path);
    let Ok(rel) = target.strip_prefix(&wt_base) else { return false };
    matches!(
        rel.components().next(),
        Some(std::path::Component::Normal(name)) if name.to_string_lossy().starts_with("turn-")
    )
}

/// Maps `path` and `cwd` into the active turn worktree when `edit_policy: "worktree"` is active.
/// Fails closed if no turn worktree exists, and rewrites absolute paths inside the live project tree.
pub fn redirect_path(ctx: &Ctx, chat_session: Option<&str>, path: &str, cwd: &str) -> Result<(String, String), String> {
    if !active(ctx) {
        return Ok((path.to_string(), cwd.to_string()));
    }
    let cwd_trimmed = cwd.trim();
    if !cwd_trimmed.is_empty() && is_in_turn_worktree(ctx, Path::new(cwd_trimmed)) {
        return Ok((path.to_string(), cwd.to_string()));
    }
    let p_trimmed = path.trim();
    if !p_trimmed.is_empty() && Path::new(p_trimmed).is_absolute() && is_in_turn_worktree(ctx, Path::new(p_trimmed)) {
        return Ok((path.to_string(), cwd.to_string()));
    }
    let project = project_dir(ctx)?;
    let tree = project.join(".penelope/worktrees").join(turn_name(chat_session));
    if !tree.is_dir() {
        return Err("NOT isolated. No turn worktree is active; refusing live-tree write under edit_policy: worktree.".to_string());
    }
    let canonical_project = std::fs::canonicalize(&project).unwrap_or_else(|_| project.clone());
    let new_cwd = map_cwd_to_tree(&canonical_project, &tree, &chosen(ctx), cwd);
    let new_path = if p_trimmed.is_empty() || !Path::new(p_trimmed).is_absolute() {
        path.to_string()
    } else {
        let p_real = crate::files::real_target(Path::new(p_trimmed));
        match p_real.strip_prefix(&canonical_project) {
            Ok(rel) if !other_repository(&canonical_project, &p_real) => tree.join(rel).display().to_string(),
            _ => path.to_string(),
        }
    };
    Ok((new_path, new_cwd))
}

/// An empty or relative `cwd` counts from the chosen folder, as it does without a worktree.
fn map_cwd_to_tree(canonical_project: &Path, tree: &Path, chosen: &Path, cwd: &str) -> String {
    let trimmed = cwd.trim();
    let base = if chosen.starts_with(canonical_project) { chosen } else { canonical_project };
    let candidate = match trimmed {
        "" | "." | "./" => base.to_path_buf(),
        _ if Path::new(trimmed).is_absolute() => PathBuf::from(trimmed),
        _ => base.join(trimmed),
    };
    let c_real = crate::files::real_target(&candidate);
    if c_real == canonical_project {
        tree.display().to_string()
    } else if other_repository(canonical_project, &c_real) {
        c_real.display().to_string()
    } else if let Ok(rel) = c_real.strip_prefix(canonical_project) {
        tree.join(rel).display().to_string()
    } else {
        cwd.to_string()
    }
}

/// Maps an empty, relative, or project `cwd` to the turn worktree once it exists, failing closed when none is active.
/// Absolute paths elsewhere (for example `/tmp`) stay as they are.
pub fn redirect_cwd(ctx: &Ctx, chat_session: Option<&str>, cwd: &str) -> Result<String, String> {
    if !active(ctx) {
        return Ok(cwd.to_string());
    }
    let trimmed = cwd.trim();
    if !trimmed.is_empty() && Path::new(trimmed).is_absolute() && is_in_turn_worktree(ctx, Path::new(trimmed)) {
        return Ok(cwd.to_string());
    }
    let project = project_dir(ctx)?;
    let tree = project.join(".penelope/worktrees").join(turn_name(chat_session));
    if !tree.is_dir() {
        return Err("NOT isolated. No turn worktree is active; refusing live-tree run under edit_policy: worktree.".to_string());
    }
    let canonical_project = std::fs::canonicalize(&project).unwrap_or_else(|_| project.clone());
    Ok(map_cwd_to_tree(&canonical_project, &tree, &chosen(ctx), cwd))
}

/// The diff of the turn worktree for the judge verdict and the one approval.
pub fn turn_diff(ctx: &Ctx, chat_session: Option<&str>) -> String {
    if !active(ctx) {
        return "the turn is not isolated.".to_string();
    }
    let Ok(project) = project_dir(ctx) else {
        return "NOT isolated. The project is no git checkout, so no turn worktree can be made.".to_string();
    };
    crate::work::diff(ctx, &project.display().to_string(), &turn_name(chat_session), false)
}

/// Removes the turn worktree and its branch when the turn changed nothing: no file differs and the branch has no
/// commit that HEAD lacks. Every `ask` of a new session makes a fresh `turn-pid<N>`, so empty ones would pile up.
/// Returns true when it removed one.
pub fn drop_if_clean(ctx: &Ctx, chat_session: Option<&str>) -> bool {
    let Ok(project) = project_dir(ctx) else { return false };
    let name = turn_name(chat_session);
    match crate::work::patch_of(&project, &name) {
        Ok(bytes) if bytes.is_empty() => {}
        _ => return false,
    }
    let ahead = std::process::Command::new("git").arg("-C").arg(&project)
        .args(["rev-list", "--count", &format!("HEAD..agent/{}", name)]).output();
    match ahead {
        Ok(out) if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "0" => {}
        _ => return false,
    }
    crate::work::remove_with_branch(&project, &name).is_ok()
}

/// Applies the turn worktree to the live tree. Refuses on dirty files in the
/// live tree, so no change is lost.
pub fn apply(ctx: &Ctx, chat_session: Option<&str>) -> String {
    let Ok(project) = project_dir(ctx) else {
        return "NOT isolated. The project is no git checkout.".to_string();
    };
    crate::work::apply(ctx, &project.display().to_string(), &turn_name(chat_session))
}

/// The judge verdict over the turn diff plus the test evidence: one line
/// (`ship it`, `fix ...` or `needs tests`), then the reason.
pub fn judge(weak: &Value, diff: &str, evidence: &str) -> Result<String, String> {
    let diff = diff.chars().take(12_000).collect::<String>();
    let evidence = evidence.chars().take(4_000).collect::<String>();
    let system = "You are the judge of a coding turn. Answer with one verdict line, then the reason. \
The verdict line is exactly one of: `ship it` (the diff is small, safe and tested), \
`fix <what>` (name the concrete fix), or `needs tests` (no test evidence).";
    let user = format!("Diff of the turn worktree:\n{}\n\nTest evidence:\n{}\n\nVerdict:", diff, if evidence.trim().is_empty() { "(no test evidence given)" } else { &evidence });
    crate::weak::ask(weak, system, &user)
}

/// Registers the three keys `edit_policy: worktree` accepts, and saves nothing.
pub fn valid_policy(v: &str) -> bool {
    matches!(v.trim(), "worktree")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn active_only_with_the_worktree_policy() {
        let dir = std::env::temp_dir().join(format!("penelope-isolated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        assert!(!active(&ctx));
        let mut ctx = ctx;
        ctx.cfg["edit_policy"] = json!("worktree");
        assert!(active(&ctx));
        assert!(valid_policy("worktree") && !valid_policy("all"));
        assert_eq!(turn_name(Some("api-abc 12")), "turn-api-abc-12");
        assert_eq!(turn_name(None), format!("turn-pid{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_makes_a_turn_worktree_and_redirect_points_writes_into_it() {
        let dir = std::env::temp_dir().join(format!("penelope-isolated-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| { std::process::Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap(); };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@example.org"]);
        run(&["config", "user.name", "T"]);
        std::fs::write(dir.join("a.txt"), "live\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "a"]);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["edit_policy"] = json!("worktree");
        let tree = ensure(&ctx, Some("sess-1")).unwrap();
        assert!(tree.join("a.txt").is_file());
        // A fresh session has no worktree yet: fail closed instead of falling back to the live tree.
        assert!(redirect_cwd(&ctx, Some("other"), "").unwrap_err().contains("No turn worktree"));
        assert_eq!(redirect_cwd(&ctx, Some("sess-1"), "").unwrap(), tree.display().to_string());
        assert_eq!(redirect_cwd(&ctx, Some("sess-1"), ".").unwrap(), tree.display().to_string());
        assert_eq!(redirect_cwd(&ctx, Some("sess-1"), "./").unwrap(), tree.display().to_string());
        std::fs::create_dir_all(dir.join("src")).unwrap();
        assert_eq!(redirect_cwd(&ctx, Some("sess-1"), "src").unwrap(), tree.join("src").display().to_string());
        assert_eq!(redirect_cwd(&ctx, Some("sess-1"), &dir.join("src").to_string_lossy()).unwrap(), tree.join("src").display().to_string());
        let link_root = std::env::temp_dir().join(format!("penelope-isolated-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link_root);
        std::os::unix::fs::symlink(&dir, &link_root).unwrap();
        assert_eq!(redirect_cwd(&ctx, Some("sess-1"), &link_root.to_string_lossy()).unwrap(), tree.display().to_string());
        assert_eq!(redirect_cwd(&ctx, Some("sess-1"), &link_root.join("src").to_string_lossy()).unwrap(), tree.join("src").display().to_string());
        assert_eq!(redirect_cwd(&ctx, Some("sess-1"), "/tmp").unwrap(), "/tmp");
        let _ = std::fs::remove_file(&link_root);
        // Callers tools::run and checker::verify fail closed when no worktree exists for the session.
        let mut no_wt_ctx = ctx.clone();
        no_wt_ctx.cfg["_session"] = json!("missing-session");
        no_wt_ctx.cfg["run_policy"] = json!("all");
        let run_err = crate::tools::run(&no_wt_ctx, "pwd", "", &dir.to_string_lossy());
        assert!(run_err.contains("NOT isolated.") && run_err.contains("No turn worktree"), "{run_err}");
        let verify_err = crate::checker::verify(&no_wt_ctx, &json!({"cwd": dir.to_string_lossy(), "test": "a.txt", "run": "true"}));
        assert!(verify_err.contains("CHECK NOT RUN:") && verify_err.contains("No turn worktree"), "{verify_err}");
        // Also when ctx.root itself is reached via a symlinked project root, redirect_cwd maps live paths into the worktree.
        let link_proj = std::env::temp_dir().join(format!("penelope-isolated-projlink-{}", std::process::id()));
        let _ = std::fs::remove_file(&link_proj);
        std::os::unix::fs::symlink(&dir, &link_proj).unwrap();
        let mut link_ctx = crate::config::load(&link_proj.join(".penelope"));
        link_ctx.cfg["edit_policy"] = json!("worktree");
        let mapped = redirect_cwd(&link_ctx, Some("sess-1"), &dir.join("src").to_string_lossy()).unwrap();
        assert!(is_in_turn_worktree(&link_ctx, Path::new(&mapped)), "{mapped}");
        assert!(mapped.ends_with("src"), "{mapped}");
        let _ = std::fs::remove_file(&link_proj);
        assert_eq!(turn_diff(&ctx, Some("sess-1")), "the worktree has no change");
        let said = crate::files::write(&ctx, "b.txt", "new\n", &tree.display().to_string());
        assert!(said.starts_with("done"), "{}", said);
        assert!(turn_diff(&ctx, Some("sess-1")).contains("b.txt"));
        assert!(!dir.join("b.txt").exists(), "the live tree is untouched");
        // Fail closed when a session has no turn worktree, and rewrite absolute live paths cleanly.
        assert!(redirect_path(&ctx, Some("other"), "b.txt", "").unwrap_err().contains("No turn worktree"));
        let abs_live = dir.join("nested/c.txt").to_string_lossy().to_string();
        let (rw_path, rw_cwd) = redirect_path(&ctx, Some("sess-1"), &abs_live, "").unwrap();
        assert!(is_in_turn_worktree(&ctx, Path::new(&rw_path)), "{}", rw_path);
        assert!(is_in_turn_worktree(&ctx, Path::new(&rw_cwd)), "{}", rw_cwd);
        assert!(!is_in_turn_worktree(&ctx, &dir));
        // A turn with a change keeps its worktree; a turn without one loses it and its branch.
        assert!(!drop_if_clean(&ctx, Some("sess-1")));
        assert!(tree.is_dir());
        let empty = ensure(&ctx, Some("sess-2")).unwrap();
        assert!(drop_if_clean(&ctx, Some("sess-2")));
        assert!(!empty.exists());
        let branches = std::process::Command::new("git").arg("-C").arg(&dir).args(["branch", "--list", "agent/turn-sess-2"]).output().unwrap();
        assert!(String::from_utf8_lossy(&branches.stdout).trim().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Run of 25.12.: the chosen folder lay inside a larger repository that ignores it, and held checkouts of its own.
    /// Every write went into an empty copy of the larger repository.
    #[cfg(unix)]
    #[test]
    fn an_ignored_folder_and_a_nested_checkout_are_edited_in_place() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("penelope-isolated-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("part/src")).unwrap();
        std::fs::create_dir_all(dir.join("private/app")).unwrap();
        std::fs::create_dir_all(dir.join("new")).unwrap();
        let git = |at: &Path, args: &[&str]| { std::process::Command::new("git").arg("-C").arg(at).args(args).output().unwrap(); };
        let start = |at: &Path| { git(at, &["init", "-q"]); git(at, &["config", "user.email", "t@example.org"]); git(at, &["config", "user.name", "T"]); };
        start(&dir);
        std::fs::write(dir.join(".gitignore"), "private/\n.penelope/\n").unwrap();
        std::fs::write(dir.join("part/src/a.txt"), "live\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "a"]);
        start(&dir.join("private/app"));
        std::fs::write(dir.join("private/app/b.txt"), "live\n").unwrap();
        git(&dir.join("private/app"), &["add", "."]);
        git(&dir.join("private/app"), &["commit", "-q", "-m", "b"]);
        let of = |folder: &str| {
            let mut c = crate::config::load(&crate::config::project_state(&dir.join(folder)));
            c.cfg["edit_policy"] = json!("worktree");
            c
        };
        assert!(!possible(&of("private")), "the larger repository ignores this folder");
        assert!(!possible(&of("new")), "no commit holds this folder yet");
        assert!(possible(&of("private/app")) && possible(&of("part")) && possible(&of("")));

        // A chosen subfolder stays the starting point inside the worktree.
        let part = of("part");
        let tree = ensure(&part, Some("s")).unwrap();
        assert_eq!(redirect_cwd(&part, Some("s"), "").unwrap(), tree.join("part").display().to_string());
        assert_eq!(redirect_cwd(&part, Some("s"), "src").unwrap(), tree.join("part/src").display().to_string());

        // A checkout inside the project is another repository: its files keep their place.
        let whole = of("");
        let app = dir.join("private/app").display().to_string();
        let file = dir.join("private/app/docs/new.md").display().to_string();
        assert_eq!(redirect_cwd(&whole, Some("s"), &app).unwrap(), app);
        assert_eq!(redirect_path(&whole, Some("s"), &file, "").unwrap(), (file, tree.display().to_string()));
        let own = dir.join("part/src/a.txt").display().to_string();
        assert_eq!(redirect_path(&whole, Some("s"), &own, "").unwrap().0, tree.join("part/src/a.txt").display().to_string());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
