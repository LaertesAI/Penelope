//! Git and its hosts. GitHub goes through `gh`, GitLab through `glab`: Penelope keeps no token of its own. The person
//! signs in once (`gh auth login --web`, `glab auth login`; the desktop starts it in its terminal) and these commands
//! carry that sign-in. Commits of Penelope carry a co-author line, config `git.coauthor` ("Name <mail>", or false).
//!
//! The state of a branch is what a list shows next to a session: on the remote or not, commits not pushed, and its pull
//! request in the colours of the host (open, draft, merged, closed).

use crate::config::Ctx;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const DEFAULT_COAUTHOR: &str = "Laertes AI <noreply@laertes.ai>";

/// The project folder of these settings: the folder that holds `.penelope`.
pub fn project_dir(ctx: &Ctx) -> PathBuf {
    if ctx.root.file_name().map(|n| n == ".penelope").unwrap_or(false) {
        ctx.root.parent().map(Path::to_path_buf).unwrap_or_else(|| ctx.root.clone())
    } else {
        ctx.root.clone()
    }
}

/// The co-author of Penelope's commits: `git.coauthor` as "Name <mail>", none for `false`, the default otherwise.
pub fn coauthor(cfg: &Value) -> Option<String> {
    match &cfg["git"]["coauthor"] {
        Value::Bool(false) => None,
        Value::String(s) if valid_person(s) => Some(s.trim().to_string()),
        _ => Some(DEFAULT_COAUTHOR.to_string()),
    }
}

fn valid_person(s: &str) -> bool {
    let t = s.trim();
    t.len() <= 120 && !t.contains('\n') && t.ends_with('>') && t.find('<').map(|i| i > 0 && t[i..].contains('@')).unwrap_or(false)
}

/// The trailer line git and the hosts read as a co-author.
pub fn trailer(cfg: &Value) -> Option<String> {
    coauthor(cfg).map(|c| format!("Co-authored-by: {}", c))
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The branch checked out in `dir`, or None outside a repository and on a detached head.
pub fn current_branch(dir: &Path) -> Option<String> {
    git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]).filter(|b| !b.is_empty() && b != "HEAD")
}

/// "github", "gitlab" or "" for the remote origin of `dir`.
pub fn host_of(dir: &Path) -> &'static str {
    let url = git(dir, &["remote", "get-url", "origin"]).unwrap_or_default();
    host_of_url(&url)
}

fn host_of_url(url: &str) -> &'static str {
    let u = url.to_lowercase();
    if u.contains("github.com") { "github" } else if u.contains("gitlab") { "gitlab" } else { "" }
}

/// The state of one branch: its upstream, the commits not on it, whether everything is pushed, and its pull request
/// when `with_pr` and the host command is signed in. An empty `branch` means the branch checked out.
pub fn branch_state(dir: &Path, branch: &str, with_pr: bool) -> Value {
    let branch = if branch.trim().is_empty() { current_branch(dir).unwrap_or_default() } else { branch.trim().to_string() };
    if branch.is_empty() || git(dir, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}", branch)]).is_none() {
        return json!({"branch": branch, "known": false});
    }
    let upstream = git(dir, &["rev-parse", "--abbrev-ref", &format!("{}@{{upstream}}", branch)]);
    let ahead = upstream.as_ref()
        .and_then(|u| git(dir, &["rev-list", "--count", &format!("{}..{}", u, branch)]))
        .and_then(|n| n.parse::<u64>().ok());
    let pushed = upstream.is_some() && ahead == Some(0);
    let pr = if with_pr { branch_pr(dir, &branch) } else { Value::Null };
    json!({"branch": branch, "known": true, "upstream": upstream, "ahead": ahead, "pushed": pushed, "pr": pr})
}

/// The newest pull request of a branch on GitHub, through gh. Null without gh, without a sign-in or without a request.
fn branch_pr(dir: &Path, branch: &str) -> Value {
    if host_of(dir) != "github" || crate::config::which("gh").is_none() {
        return Value::Null;
    }
    let out = Command::new("gh").current_dir(dir)
        .args(["pr", "list", "--head", branch, "--state", "all", "--limit", "1", "--json", "number,state,isDraft,url,title"]).output();
    let Ok(out) = out else { return Value::Null };
    if !out.status.success() {
        return Value::Null;
    }
    let list: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    match list.as_array().and_then(|a| a.first()) {
        Some(p) => json!({"number": p["number"], "title": p["title"], "url": p["url"], "state": pr_state(p["state"].as_str().unwrap_or(""), p["isDraft"].as_bool().unwrap_or(false))}),
        None => Value::Null,
    }
}

/// open, draft, merged or closed, from the words of GitHub and GitLab.
fn pr_state(state: &str, draft: bool) -> &'static str {
    match state.to_ascii_lowercase().as_str() {
        "merged" => "merged",
        "closed" => "closed",
        _ if draft => "draft",
        _ => "open",
    }
}

/// The sign-in state of the hosts: for gh and glab whether the command is installed and signed in, and the account.
pub fn hosts() -> Value {
    let row = |host: &str, cli: &str, login: &str| {
        let installed = crate::config::which(cli).is_some();
        let (signed_in, account) = if installed {
            match Command::new(cli).args(["auth", "status"]).output() {
                Ok(o) => {
                    let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
                    (o.status.success(), account_of(&text))
                }
                Err(_) => (false, String::new()),
            }
        } else {
            (false, String::new())
        };
        json!({"host": host, "cli": cli, "installed": installed, "signed_in": signed_in, "account": account, "login": login})
    };
    json!([row("github", "gh", "gh auth login --web"), row("gitlab", "glab", "glab auth login")])
}

/// The account name in the output of `gh auth status` or `glab auth status`.
fn account_of(text: &str) -> String {
    for marker in ["account ", "Logged in to gitlab.com as ", " as "] {
        if let Some(i) = text.find(marker) {
            let rest = &text[i + marker.len()..];
            let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.').collect();
            if !name.is_empty() {
                return name;
            }
        }
    }
    String::new()
}

/// A GitLab merge request link: (project path, number).
fn gitlab_ref(reference: &str) -> Option<(String, u64)> {
    let r = reference.trim();
    let i = r.find("/-/merge_requests/")?;
    let number = r[i + 18..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?;
    let path = r[..i].splitn(4, '/').nth(3)?.to_string();
    Some((path, number))
}

/// owner/repo of a GitHub pull request link.
fn github_repo(url: &str) -> String {
    url.split("github.com/").nth(1).map(|rest| rest.split('/').take(2).collect::<Vec<_>>().join("/")).unwrap_or_default()
}

/// A pull request (GitHub, through gh) or merge request (GitLab, through glab) as one object the interfaces show:
/// host, repo, number, title, url, state, author, additions, deletions, files, mergeable, checks, head, base.
/// `reference` is a link, or a number of the repository in `dir`.
pub fn pr_view(dir: &Path, reference: &str) -> Result<Value, String> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err("NOT read. Name a pull request: its link or its number.".to_string());
    }
    if let Some((path, number)) = gitlab_ref(reference) {
        return mr_view(dir, &path, number);
    }
    if crate::config::which("gh").is_none() {
        return Err("NOT read. The gh command is not installed; GitHub links need it (gh auth login --web signs in).".to_string());
    }
    let out = Command::new("gh").current_dir(dir)
        .args(["pr", "view", reference, "--json", "number,title,url,state,author,additions,deletions,changedFiles,mergeable,headRefName,baseRefName,isDraft,statusCheckRollup"])
        .output().map_err(|e| format!("NOT read. gh could not start: {}", e))?;
    if !out.status.success() {
        return Err(format!("NOT read. gh: {}", String::from_utf8_lossy(&out.stderr).trim().chars().take(300).collect::<String>()));
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("NOT read. gh answered no JSON: {}", e))?;
    Ok(github_pr(&v))
}

fn github_pr(v: &Value) -> Value {
    let (mut passed, mut failed, mut pending) = (0u64, 0u64, 0u64);
    for c in v["statusCheckRollup"].as_array().cloned().unwrap_or_default() {
        let status = c["status"].as_str().unwrap_or("COMPLETED");
        let conclusion = c["conclusion"].as_str().or(c["state"].as_str()).unwrap_or("").to_ascii_uppercase();
        if status != "COMPLETED" && conclusion.is_empty() || conclusion == "PENDING" {
            pending += 1;
        } else if matches!(conclusion.as_str(), "SUCCESS" | "NEUTRAL" | "SKIPPED") {
            passed += 1;
        } else {
            failed += 1;
        }
    }
    let url = v["url"].as_str().unwrap_or("");
    json!({
        "host": "github", "repo": github_repo(url), "number": v["number"], "title": v["title"], "url": url,
        "state": pr_state(v["state"].as_str().unwrap_or(""), v["isDraft"].as_bool().unwrap_or(false)),
        "author": v["author"]["login"], "additions": v["additions"], "deletions": v["deletions"], "files": v["changedFiles"],
        "mergeable": v["mergeable"].as_str() == Some("MERGEABLE"), "checks": {"passed": passed, "failed": failed, "pending": pending},
        "head": v["headRefName"], "base": v["baseRefName"],
    })
}

fn mr_view(dir: &Path, path: &str, number: u64) -> Result<Value, String> {
    if crate::config::which("glab").is_none() {
        return Err("NOT read. The glab command is not installed; GitLab links need it (glab auth login signs in).".to_string());
    }
    let out = Command::new("glab").current_dir(dir).args(["mr", "view", &number.to_string(), "-R", path, "-F", "json"]).output()
        .map_err(|e| format!("NOT read. glab could not start: {}", e))?;
    if !out.status.success() {
        return Err(format!("NOT read. glab: {}", String::from_utf8_lossy(&out.stderr).trim().chars().take(300).collect::<String>()));
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("NOT read. glab answered no JSON: {}", e))?;
    Ok(json!({
        "host": "gitlab", "repo": path, "number": number, "title": v["title"], "url": v["web_url"],
        "state": pr_state(v["state"].as_str().unwrap_or(""), v["draft"].as_bool().unwrap_or(false)),
        "author": v["author"]["username"], "additions": Value::Null, "deletions": Value::Null, "files": Value::Null,
        "mergeable": v["merge_status"].as_str() == Some("can_be_merged"), "checks": {"passed": 0, "failed": 0, "pending": 0},
        "head": v["source_branch"], "base": v["target_branch"],
    }))
}

/// The flag of a merge method: merge (default), squash or rebase.
fn method_flag(method: &str) -> Result<&'static str, String> {
    match method.trim().to_ascii_lowercase().as_str() {
        "" | "merge" => Ok("--merge"),
        "squash" => Ok("--squash"),
        "rebase" => Ok("--rebase"),
        other => Err(format!("NOT merged. {} is no merge method: merge, squash or rebase.", other)),
    }
}

/// Merges a pull request or merge request. The caller has the person's yes; this function asks nobody.
pub fn pr_merge(dir: &Path, reference: &str, method: &str) -> Result<String, String> {
    let flag = method_flag(method)?;
    let reference = reference.trim();
    if reference.is_empty() {
        return Err("NOT merged. Name a pull request: its link or its number.".to_string());
    }
    let mut cmd = match gitlab_ref(reference) {
        Some((path, number)) => {
            if crate::config::which("glab").is_none() { return Err("NOT merged. The glab command is not installed.".to_string()); }
            let mut c = Command::new("glab");
            c.args(["mr", "merge", &number.to_string(), "-R", &path, "--yes"]);
            if flag == "--squash" { c.arg("--squash"); }
            if flag == "--rebase" { c.arg("--rebase"); }
            c
        }
        None => {
            if crate::config::which("gh").is_none() { return Err("NOT merged. The gh command is not installed.".to_string()); }
            let mut c = Command::new("gh");
            c.args(["pr", "merge", reference, flag]);
            c
        }
    };
    let out = cmd.current_dir(dir).output().map_err(|e| format!("NOT merged. The host command could not start: {}", e))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(format!("merged {} ({})\n{}", reference, flag.trim_start_matches('-'), text.trim()))
    } else {
        Err(format!("NOT merged. {}", text.trim().chars().take(400).collect::<String>()))
    }
}

/// The tool `pr_view`: one line per field, for the model.
pub fn pr_view_tool(ctx: &Ctx, reference: &str, cwd: &str) -> String {
    let dir = if cwd.is_empty() { project_dir(ctx) } else { PathBuf::from(cwd) };
    match pr_view(&dir, reference) {
        Ok(v) => pr_text(&v),
        Err(e) => e,
    }
}

/// The tool `pr_merge`: the person's yes first, unless "edit_policy" is "all".
pub fn pr_merge_tool(ctx: &Ctx, reference: &str, method: &str, cwd: &str) -> String {
    let dir = if cwd.is_empty() { project_dir(ctx) } else { PathBuf::from(cwd) };
    if let Err(e) = method_flag(method) {
        return e;
    }
    if ctx.cfg["edit_policy"].as_str() == Some("never") {
        return "NOT merged. The mode is read-only.".to_string();
    }
    if ctx.cfg["edit_policy"].as_str() != Some("all") {
        let what = format!("Merge the pull request {} ({})", reference.trim(), if method.trim().is_empty() { "merge" } else { method.trim() });
        match crate::tools::ask_person(&what, &dir.display().to_string(), "command", "") {
            Some(true) => {}
            Some(false) => return "NOT merged. The user declined this merge.".to_string(),
            None => return "NOT merged. Nobody can confirm here. The user can merge with penelope pr merge REF --yes.".to_string(),
        }
    }
    match pr_merge(&dir, reference, method) {
        Ok(t) | Err(t) => t,
    }
}

fn pr_text(v: &Value) -> String {
    let n = |k: &str| v[k].as_u64().map(|x| x.to_string()).unwrap_or_else(|| "?".to_string());
    format!("{} #{} {}\nstate {} · author {} · +{} −{} · {} files · mergeable {} · checks {} passed, {} failed, {} pending\n{} → {}\n{}",
            v["repo"].as_str().unwrap_or(""), n("number"), v["title"].as_str().unwrap_or(""), v["state"].as_str().unwrap_or(""),
            v["author"].as_str().unwrap_or("?"), n("additions"), n("deletions"), n("files"), v["mergeable"].as_bool().unwrap_or(false),
            v["checks"]["passed"], v["checks"]["failed"], v["checks"]["pending"],
            v["head"].as_str().unwrap_or("?"), v["base"].as_str().unwrap_or("?"), v["url"].as_str().unwrap_or(""))
}

/// `penelope git hosts | branch [NAME] [--json]`.
pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let json_out = args.iter().any(|a| a == "--json");
    let rest: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    match rest.first().map(|s| s.as_str()).unwrap_or("hosts") {
        "hosts" => {
            let rows = hosts();
            if json_out { return Ok(rows.to_string()); }
            Ok(rows.as_array().unwrap().iter().map(|r| format!("{:<7} {:<5} {}", r["host"].as_str().unwrap_or(""), r["cli"].as_str().unwrap_or(""),
                if !r["installed"].as_bool().unwrap_or(false) { "not installed".to_string() }
                else if r["signed_in"].as_bool().unwrap_or(false) { format!("signed in {}", r["account"].as_str().unwrap_or("")) }
                else { format!("not signed in: {}", r["login"].as_str().unwrap_or("")) })).collect::<Vec<_>>().join("\n") + "\n")
        }
        "branch" => {
            let v = branch_state(&project_dir(ctx), rest.get(1).map(|s| s.as_str()).unwrap_or(""), true);
            if json_out { return Ok(v.to_string()); }
            if !v["known"].as_bool().unwrap_or(false) { return Ok(format!("no branch {}\n", v["branch"].as_str().unwrap_or(""))); }
            let pr = if v["pr"].is_null() { String::new() } else { format!(" · PR #{} {}", v["pr"]["number"], v["pr"]["state"].as_str().unwrap_or("")) };
            Ok(format!("{} · {}{}\n", v["branch"].as_str().unwrap_or(""),
                       if v["pushed"].as_bool().unwrap_or(false) { "pushed".to_string() } else if v["upstream"].is_null() { "not on the remote".to_string() }
                       else { format!("{} commits not pushed", v["ahead"]) }, pr))
        }
        other => Err(format!("unknown git command {}. penelope git hosts | branch [NAME] [--json]", other)),
    }
}

/// `penelope pr view REF [--json] | merge REF [--squash|--rebase] --yes`.
pub fn pr_cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let dir = project_dir(ctx);
    let rest: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let reference = rest.get(1).map(|s| s.as_str()).unwrap_or("");
    match rest.first().map(|s| s.as_str()).unwrap_or("") {
        "view" => {
            let v = pr_view(&dir, reference)?;
            Ok(if args.iter().any(|a| a == "--json") { v.to_string() } else { pr_text(&v) + "\n" })
        }
        "merge" => {
            if !args.iter().any(|a| a == "--yes") {
                return Err("NOT merged. Add --yes to merge from the command line.".to_string());
            }
            let method = if args.iter().any(|a| a == "--squash") { "squash" } else if args.iter().any(|a| a == "--rebase") { "rebase" } else { "merge" };
            pr_merge(&dir, reference, method).map(|t| t + "\n")
        }
        _ => Err("penelope pr view REF [--json] | merge REF [--squash|--rebase] --yes".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_coauthor_is_laertes_ai_unless_the_config_names_another_or_none() {
        assert_eq!(trailer(&json!({})).unwrap(), "Co-authored-by: Laertes AI <noreply@laertes.ai>");
        assert_eq!(coauthor(&json!({"git": {"coauthor": "Laertes AI <123+laertes-ai[bot]@users.noreply.github.com>"}})).unwrap(),
                   "Laertes AI <123+laertes-ai[bot]@users.noreply.github.com>");
        assert_eq!(coauthor(&json!({"git": {"coauthor": false}})), None);
        assert_eq!(coauthor(&json!({"git": {"coauthor": "no mail"}})).unwrap(), DEFAULT_COAUTHOR, "a broken value falls back");
        assert_eq!(coauthor(&json!({"git": {"coauthor": "X <a@b>\nEvil: y"}})).unwrap(), DEFAULT_COAUTHOR, "no second line");
    }

    #[test]
    fn links_and_states_of_both_hosts_are_read() {
        assert_eq!(host_of_url("git@github.com:LaertesAI/Penelope.git"), "github");
        assert_eq!(host_of_url("https://gitlab.example.org/g/p.git"), "gitlab");
        assert_eq!(gitlab_ref("https://gitlab.com/group/sub/proj/-/merge_requests/42#note"), Some(("group/sub/proj".to_string(), 42)));
        assert_eq!(gitlab_ref("https://github.com/o/r/pull/3"), None);
        assert_eq!(github_repo("https://github.com/LaertesAI/Penelope/pull/92"), "LaertesAI/Penelope");
        assert_eq!((pr_state("MERGED", false), pr_state("OPEN", true), pr_state("OPEN", false), pr_state("closed", false)), ("merged", "draft", "open", "closed"));
        assert!(method_flag("octopus").unwrap_err().starts_with("NOT merged."));
        assert_eq!(account_of("  ✓ Logged in to github.com account potionodevil (keyring)"), "potionodevil");
    }

    #[test]
    fn a_github_answer_becomes_one_object_with_check_counts() {
        let v = json!({"number": 92, "title": "CI", "url": "https://github.com/LaertesAI/Penelope/pull/92", "state": "OPEN", "isDraft": false,
            "author": {"login": "potionodevil"}, "additions": 21, "deletions": 21, "changedFiles": 2, "mergeable": "MERGEABLE",
            "headRefName": "fix/ci", "baseRefName": "main",
            "statusCheckRollup": [{"status": "COMPLETED", "conclusion": "SUCCESS"}, {"status": "COMPLETED", "conclusion": "FAILURE"}, {"status": "IN_PROGRESS", "conclusion": ""}]});
        let pr = github_pr(&v);
        assert_eq!(pr["repo"], "LaertesAI/Penelope");
        assert_eq!(pr["state"], "open");
        assert_eq!(pr["mergeable"], true);
        assert_eq!(pr["checks"], json!({"passed": 1, "failed": 1, "pending": 1}));
        assert!(pr_text(&pr).contains("+21 −21 · 2 files"));
    }

    #[test]
    fn a_branch_shows_whether_it_is_pushed() {
        let dir = std::env::temp_dir().join(format!("penelope-git-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str], at: &Path| { Command::new("git").arg("-C").arg(at).args(args).output().unwrap(); };
        let remote = dir.join("remote.git");
        let work = dir.join("work");
        Command::new("git").args(["init", "-q", "--bare"]).arg(&remote).output().unwrap();
        Command::new("git").args(["clone", "-q"]).arg(&remote).arg(&work).output().unwrap();
        run(&["config", "user.email", "t@example.org"], &work);
        run(&["config", "user.name", "T"], &work);
        run(&["checkout", "-q", "-b", "feat/x"], &work);
        std::fs::write(work.join("a.txt"), "a").unwrap();
        run(&["add", "a.txt"], &work);
        run(&["commit", "-q", "-m", "a"], &work);
        let v = branch_state(&work, "", false);
        assert_eq!((v["branch"].as_str(), v["pushed"].as_bool(), v["upstream"].is_null()), (Some("feat/x"), Some(false), true), "{}", v);
        run(&["push", "-q", "-u", "origin", "feat/x"], &work);
        let v = branch_state(&work, "feat/x", false);
        assert_eq!((v["pushed"].as_bool(), v["ahead"].as_u64()), (Some(true), Some(0)), "{}", v);
        std::fs::write(work.join("b.txt"), "b").unwrap();
        run(&["add", "b.txt"], &work);
        run(&["commit", "-q", "-m", "b"], &work);
        let v = branch_state(&work, "feat/x", false);
        assert_eq!((v["pushed"].as_bool(), v["ahead"].as_u64()), (Some(false), Some(1)), "{}", v);
        assert_eq!(branch_state(&work, "nope", false)["known"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
