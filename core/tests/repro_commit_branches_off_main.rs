//! The person asked that Penelope create the branch itself and open the pull request, instead of ever committing on
//! main. Before the change git_commit staged the files on whatever branch the repository had, so a fresh repository got
//! its commit on main and rule 12 was only a sentence in the prompt.
//!
//! This test makes a repository, commits one file while HEAD points at the default branch, and asks for the branch.

use serde_json::json;
use std::process::Command;

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

#[test]
fn a_commit_on_the_default_branch_lands_on_a_new_branch() {
    let dir = std::env::temp_dir().join(format!("penelope-repro-branch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    if !Command::new("git").current_dir(&dir).args(["init", "-q"]).output().map(|o| o.status.success()).unwrap_or(false) {
        return;
    }
    git(&dir, &["config", "user.email", "test@example.org"]);
    git(&dir, &["config", "user.name", "Test"]);
    let start = git(&dir, &["symbolic-ref", "--short", "HEAD"]);
    assert!(!start.is_empty(), "a fresh repository names its default branch");
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();

    let mut ctx = penelope_core::config::load(&dir.join(".penelope"));
    ctx.cfg["edit_policy"] = json!("all");
    let said = penelope_core::tools::git_commit(
        &ctx,
        &json!(["a.txt"]),
        "feat(git): let the commit open the branch",
        &dir.to_string_lossy(),
    );

    assert!(said.starts_with("committed 1 files"), "{}", said);
    assert!(said.contains("feat/git-let-the-commit-open-the-branch"), "the answer names the branch: {}", said);
    let now = git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    assert_ne!(now, start, "the commit is not left on {}", start);
    assert_eq!(now, "feat/git-let-the-commit-open-the-branch");
    // The default branch must not even exist as a ref: the commit lives on the new branch only.
    let default_exists = Command::new("git")
        .current_dir(&dir)
        .args(["rev-parse", "--verify", "--quiet", &start])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(!default_exists, "{} stays empty, the commit lives on {}", start, now);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_branch_name_follows_the_message() {
    let dir = std::env::temp_dir().join(format!("penelope-repro-branch2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    if !Command::new("git").current_dir(&dir).args(["init", "-q"]).output().map(|o| o.status.success()).unwrap_or(false) {
        return;
    }
    git(&dir, &["config", "user.email", "test@example.org"]);
    git(&dir, &["config", "user.name", "Test"]);
    std::fs::write(dir.join("b.txt"), "two\n").unwrap();
    let mut ctx = penelope_core::config::load(&dir.join(".penelope"));
    ctx.cfg["edit_policy"] = json!("all");
    let said = penelope_core::tools::git_commit(&ctx, &json!(["b.txt"]), "fix: Reparatur der Sidebar", &dir.to_string_lossy());
    assert!(said.contains("fix/reparatur-der-sidebar"), "a plain fix message: {}", said);
    let _ = std::fs::remove_dir_all(&dir);
}