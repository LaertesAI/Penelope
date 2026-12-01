//! Keeps the runtime state of `.penelope` out of `git status`.
//!
//! A run writes into `.penelope` (clusters, inbox, stats, usage, locks, run logs). In a git project those files show
//! up as untracked or modified, and a run that reports on `git status` sees its own files. `ensure` writes
//! `.penelope/.gitignore` with the runtime patterns and, in a git project, the same patterns under `.git/info/exclude`,
//! so the result holds even where `.penelope/.gitignore` is not committed. Settings (`config.json`), the cluster
//! profiles, mods and apps stay trackable.

use std::fs;
use std::path::Path;

const MARK: &str = "# penelope runtime state";

/// The patterns of the runtime state, relative to the `.penelope` folder.
const PATTERNS: &[&str] = &[
    "/runs/",
    "/clusters/*",
    "!/clusters/profiles/",
    "/inbox.jsonl*",
    "/stats.json",
    "/usage.json",
    "/factories.json",
    "/taint.json",
    "/sessions.json",
    "/mods.json",
    "*.lock",
    "/factories/*/runs.log",
    "/factories/*/runs.jsonl",
    "/factories/*/running.json",
    "/approvals/",
    "/staging/",
    "/tmp/",
    "/sessions/",
    "/history/",
    "*.tmp",
    ".*.tmp-*",
    "/.gitignore",
];

fn block(prefix: &str) -> String {
    let mut out = format!("{}\n", MARK);
    for p in PATTERNS {
        match p.strip_prefix('!') {
            Some(rest) => out.push_str(&format!("!/{}{}\n", prefix, rest.trim_start_matches('/'))),
            None if p.starts_with('/') => out.push_str(&format!("/{}{}\n", prefix, p.trim_start_matches('/'))),
            None if prefix.is_empty() => out.push_str(&format!("{}\n", p)),
            // A bare glob must not leave the folder: `*.lock` in the exclude file would hide Cargo.lock too.
            None => out.push_str(&format!("/{}**/{}\n", prefix, p)),
        }
    }
    out
}

fn add_block(path: &Path, text: &str) -> std::io::Result<()> {
    let old = fs::read_to_string(path).unwrap_or_default();
    if old.lines().any(|l| l.trim() == MARK) {
        return Ok(());
    }
    let mut next = old;
    if !next.is_empty() && !next.ends_with('\n') { next.push('\n'); }
    next.push_str(text);
    if let Some(dir) = path.parent() { fs::create_dir_all(dir)?; }
    crate::fslock::write_atomic(path, next.as_bytes())
}

/// The `.git` folder of the project that holds `root`, when it is a git project with a `.git` folder.
fn git_dir(project: &Path) -> Option<std::path::PathBuf> {
    let dot = project.join(".git");
    if dot.is_dir() { return Some(dot); }
    // A worktree or submodule has a `.git` file: `gitdir: PATH`. Its info/exclude is shared in the common dir.
    let text = fs::read_to_string(&dot).ok()?;
    let target = text.trim().strip_prefix("gitdir:")?.trim();
    let dir = if Path::new(target).is_absolute() { Path::new(target).to_path_buf() } else { project.join(target) };
    let common = fs::read_to_string(dir.join("commondir")).ok().map(|c| dir.join(c.trim()));
    Some(common.unwrap_or(dir))
}

/// Writes `.penelope/.gitignore` and, in a git project, the entries of `.git/info/exclude`. Safe to call on every
/// run: a file that holds the block already stays as it is, and a failure is silent (the run goes on).
pub fn ensure(root: &Path) {
    if !root.is_dir() && fs::create_dir_all(root).is_err() { return; }
    let _ = add_block(&root.join(".gitignore"), &block(""));
    let project = match root.parent() { Some(p) => p, None => return };
    let Some(git) = git_dir(project) else { return };
    let name = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| ".penelope".to_string());
    let _ = add_block(&git.join("info").join("exclude"), &block(&format!("{}/", name)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("penelope-ignore-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(dir).output().unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "x").unwrap();
    }

    fn runtime_files(root: &Path) -> Vec<&'static str> {
        let runtime = ["runs/a/b.json", "clusters/c-1.json", "clusters/c-1/memory.md", "inbox.jsonl", "inbox.jsonl.1", "stats.json", "usage.json",
                       "gates.lock", "inbox.lock", "factories.json", "factories/x/runs.log", "factories/x/runs.jsonl", "factories/x/running.json",
                       "staging/f", "tmp/f", "sessions/s.json", "history/h", ".factories.json.tmp-1-2"];
        for f in runtime { touch(&root.join(f)); }
        runtime.to_vec()
    }

    #[test]
    fn the_gitignore_hides_runtime_state_and_keeps_settings_profiles_mods_and_apps() {
        let d = temp("gitignore");
        git(&d, &["init", "-q"]);
        let root = d.join(".penelope");
        let kept = ["config.json", "clusters/profiles/p.json", "mods/m/mod.json", "apps/a/index.html"];
        for f in kept { touch(&root.join(f)); }
        let hidden = runtime_files(&root);
        ensure(&root);
        let listed = git(&d, &["status", "--porcelain", "--untracked-files=all"]);
        for f in kept { assert!(listed.contains(&format!(".penelope/{}", f)), "{} must stay visible: {}", f, listed); }
        for f in hidden { assert!(!listed.contains(f), "{} must be hidden: {}", f, listed); }
        assert!(!listed.contains(".penelope/.gitignore"), "{}", listed);
        assert!(root.join(".gitignore").is_file());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_exclude_file_alone_does_the_same_when_the_gitignore_is_not_committed_or_is_removed() {
        let d = temp("exclude");
        git(&d, &["init", "-q"]);
        let root = d.join(".penelope");
        touch(&root.join("config.json"));
        touch(&root.join("clusters/profiles/p.json"));
        let hidden = runtime_files(&root);
        ensure(&root);
        fs::remove_file(root.join(".gitignore")).unwrap();
        let listed = git(&d, &["status", "--porcelain", "--untracked-files=all"]);
        assert!(listed.contains(".penelope/config.json") && listed.contains(".penelope/clusters/profiles/p.json"), "{}", listed);
        for f in hidden { assert!(!listed.contains(f), "{} must be hidden: {}", f, listed); }
        touch(&d.join("Cargo.lock"));
        assert!(git(&d, &["status", "--porcelain"]).contains("Cargo.lock"), "a lock file outside .penelope stays visible");
        let exclude = fs::read_to_string(d.join(".git/info/exclude")).unwrap();
        assert!(exclude.contains("/.penelope/runs/") && exclude.contains("!/.penelope/clusters/profiles/"), "{}", exclude);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn ensure_twice_changes_nothing_and_keeps_the_lines_of_the_user() {
        let d = temp("twice");
        git(&d, &["init", "-q"]);
        let root = d.join(".penelope");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".gitignore"), "my-notes.txt").unwrap();
        ensure(&root);
        let (a, b) = (fs::read_to_string(root.join(".gitignore")).unwrap(), fs::read_to_string(d.join(".git/info/exclude")).unwrap());
        ensure(&root);
        assert_eq!((fs::read_to_string(root.join(".gitignore")).unwrap(), fs::read_to_string(d.join(".git/info/exclude")).unwrap()), (a.clone(), b));
        assert!(a.starts_with("my-notes.txt\n") && a.matches(MARK).count() == 1, "{}", a);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_project_without_git_gets_the_gitignore_only() {
        let d = temp("nogit");
        let root = d.join(".penelope");
        ensure(&root);
        assert!(root.join(".gitignore").is_file());
        assert!(!d.join(".git").exists());
        let _ = fs::remove_dir_all(&d);
    }
}
