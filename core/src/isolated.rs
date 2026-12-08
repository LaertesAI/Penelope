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

/// Maps an empty or project `cwd` to the turn worktree once it exists.
/// Absolute paths elsewhere (for example `/tmp`) stay as they are.
pub fn redirect_cwd(ctx: &Ctx, chat_session: Option<&str>, cwd: &str) -> String {
    if !active(ctx) {
        return cwd.to_string();
    }
    let name = turn_name(chat_session);
    let Ok(project) = project_dir(ctx) else { return cwd.to_string() };
    let tree = project.join(".penelope/worktrees").join(&name);
    if !tree.is_dir() {
        return cwd.to_string();
    }
    let trimmed = cwd.trim();
    if trimmed.is_empty() || Path::new(trimmed) == project {
        return tree.display().to_string();
    }
    cwd.to_string()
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
        // A fresh session has no worktree yet: the live tree stays.
        assert_eq!(redirect_cwd(&ctx, Some("other"), ""), "");
        assert_eq!(redirect_cwd(&ctx, Some("sess-1"), ""), tree.display().to_string());
        assert_eq!(turn_diff(&ctx, Some("sess-1")), "the worktree has no change");
        let said = crate::files::write(&ctx, "b.txt", "new\n", &tree.display().to_string());
        assert!(said.starts_with("done"), "{}", said);
        assert!(turn_diff(&ctx, Some("sess-1")).contains("b.txt"));
        assert!(!dir.join("b.txt").exists(), "the live tree is untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
