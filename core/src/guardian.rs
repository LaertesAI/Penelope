//! The Code Guardian as a task of a Blob: reviews the new commits of watched repositories, keeps small fixes whose
//! tests pass and opens a pull request. It replaces `agents/code-guardian/guardian.sh` and keeps its rules:
//! its own clone, tests run outside the model, at most 30 changed lines per fix, a branch `guardian/<sha>` and a pull
//! request, never a push to the default branch, no merge.
//!
//! The clones live under `~/.penelope/blob-guardian/`, outside the folders a model may not write.

use crate::blobtasks::{git, gh, head_of, local_repo, Cmd, Host, Outcome, Step, Task, TaskState, TurnAsk};
use crate::config::Ctx;
use crate::i18n::{pick, Lang};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const BOT_NAME: &str = "Laertes Code Guardian";
const MAX_LINES_PER_FIX: u64 = 30;
const AGENT_FILE: &str = include_str!("../../agents/code-guardian/agent.json");

/// The timer of the old script, when it is still switched on.
pub fn old_timer(config_home: &Path) -> Option<PathBuf> {
    let unit = config_home.join("systemd").join("user");
    unit.join("timers.target.wants").join(OLD_TIMER).symlink_metadata().is_ok().then(|| unit.join(OLD_TIMER))
}

pub const OLD_TIMER: &str = "code-guardian.timer";

/// Switches the old timer off. Only ever on a click of the person.
pub fn disable_old_timer(host: &dyn Host) -> Result<(), String> {
    let x = host.exec(&Cmd::new("systemctl", &["--user", "disable", "--now", OLD_TIMER]))?;
    if x.code != 0 {
        return Err(x.err.trim().to_string());
    }
    Ok(())
}

/// Creates the Blob from the template (or keeps the one of that name) and gives it the guardian task.
pub fn create(ctx: &Ctx, name: &str, task: Task, now: u64) -> Result<Task, String> {
    let name = name.trim().trim_start_matches('$').to_lowercase();
    if name.is_empty() || name.len() > 32 || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') {
        return Err("A name is 1 to 32 lower case letters, digits, _ or -.".to_string());
    }
    let task = Task { kind: "guardian".into(), ..task };
    if crate::agents::entry(ctx, &name).is_none() {
        let t: Value = serde_json::from_str(AGENT_FILE).map_err(|e| e.to_string())?;
        let spec = crate::agents::Spec {
            name: name.clone(), role: t["role"].as_str().unwrap_or("lead").into(), thinking: t["thinking"].as_str().unwrap_or("high").into(),
            goal: t["goal"].as_str().unwrap_or("").into(), max_steps: t["max_steps"].as_u64().unwrap_or(40) as usize,
            budget_eur: t["budget_eur"].as_f64().unwrap_or(1.0), budget_period: "daily".into(), verify: true,
            language: crate::i18n::of(&ctx.cfg).code().into(), ..Default::default()
        };
        crate::agents::create_entry(ctx, &spec, "person", "", "none", &[])?;
    }
    let existing = crate::blobtasks::list(ctx, &name).into_iter().find(|t| t.kind == "guardian").map(|t| t.id).unwrap_or_default();
    crate::blobtasks::save(ctx, &name, Task { id: existing, enabled: true, ..task }, now)
}

fn home(ctx: &Ctx, name: &str) -> PathBuf {
    if let Some(p) = ctx.cfg["_guardian_home"].as_str() {
        return PathBuf::from(p);
    }
    let root = crate::brief::sha256_hex(ctx.root.to_string_lossy().as_bytes());
    crate::platform::penelope_home().join("blob-guardian").join(&root[..8]).join(name)
}

/// The head the old script reviewed last, so switching over does not skip or repeat commits.
fn old_head(repo: &str) -> Option<String> {
    let file = crate::platform::penelope_home().join("guardian").join("state").join(format!("{}.sha", repo.replace('/', "__")));
    fs::read_to_string(file).ok().map(|s| s.trim().to_string()).filter(|s| crate::blobtasks::is_sha(s))
}

pub fn run(host: &dyn Host, ctx: &Ctx, name: &str, task: &Task, s: &mut TaskState, cancel: &AtomicBool) -> Outcome {
    let mut o = Outcome { trigger: crate::blobtasks::trigger_word(ctx, task), quiet: true, ..Outcome::default() };
    let mut lines = Vec::new();
    let mut errors = Vec::new();
    for repo in &task.repos {
        if cancel.load(Ordering::SeqCst) {
            errors.push("stopped".to_string());
            break;
        }
        match review(host, ctx, name, task, repo, s, cancel, &mut o) {
            Ok(Some(line)) => {
                o.quiet = false;
                lines.push(line);
            }
            Ok(None) => {}
            Err(e) => {
                o.quiet = false;
                o.steps.push(Step { text: format!("{}: {}", repo, e), ok: false });
                errors.push(format!("{}: {}", repo, e));
            }
        }
    }
    o.result = lines.join("\n");
    if !errors.is_empty() {
        o.error = Some(errors.join("; "));
    }
    o
}

enum Tests {
    Green(String),
    Red(i32),
    NoRunner,
}

/// Runs the tests that cover the changed files, outside the model: a model that read commit text may not start them.
fn run_tests(host: &dyn Host, dir: &Path, target: &Path, task: &Task, changed: &[String]) -> Result<Tests, String> {
    let nice = |args: &[&str], minutes: u64| -> Result<Tests, String> {
        let (program, rest): (&str, Vec<&str>) = if cfg!(unix) { ("nice", [&["-n", "15"], args].concat()) } else { (args[0], args[1..].to_vec()) };
        let mut cmd = Cmd::new(program, &rest).at(dir).within(Duration::from_secs(minutes * 60));
        cmd.env.push(("CARGO_TARGET_DIR".into(), target.display().to_string()));
        cmd.env.push(("PENELOPE_HOME".into(), crate::blobtasks::review_home().display().to_string()));
        // Debug info and incremental files made the build folder of the old guardian 28 GB large.
        for (key, value) in [("CARGO_INCREMENTAL", "0"), ("CARGO_PROFILE_DEV_DEBUG", "0"), ("CARGO_PROFILE_TEST_DEBUG", "0")] {
            cmd.env.push((key.into(), value.into()));
        }
        let x = host.exec(&cmd)?;
        if x.code != 0 {
            return Ok(Tests::Red(x.code));
        }
        let all = format!("{}\n{}", x.out, x.err);
        let line = all.lines().rev().find(|l| l.contains("test result") || l.contains("passed") || l.contains("ok")).unwrap_or("").chars().take(120).collect();
        Ok(Tests::Green(line))
    };
    if !task.test_cmd.trim().is_empty() {
        let shell = if cfg!(windows) { ["cmd", "/C"] } else { ["sh", "-c"] };
        return nice(&[shell[0], shell[1], task.test_cmd.trim()], 30);
    }
    if dir.join("Cargo.toml").is_file() {
        let mut crates: Vec<String> = Vec::new();
        for file in changed {
            let mut d = Path::new(file).parent();
            while let Some(p) = d.filter(|p| !p.as_os_str().is_empty() && !dir.join(p).join("Cargo.toml").is_file()) {
                d = p.parent();
            }
            let manifest = dir.join(d.unwrap_or(Path::new(""))).join("Cargo.toml");
            let text = fs::read_to_string(manifest).unwrap_or_default();
            if let Some(n) = text.lines().find_map(|l| l.strip_prefix("name")?.trim_start().strip_prefix('=')).map(|v| v.trim().trim_matches('"').to_string()) {
                crates.push(n);
            }
        }
        crates.sort();
        crates.dedup();
        let mut args = vec!["cargo", "test", "-q", "-j", "4"];
        for c in &crates {
            args.extend(["-p", c.as_str()]);
        }
        return nice(&args, 45);
    }
    if fs::read_to_string(dir.join("package.json")).is_ok_and(|t| t.contains("\"test\"")) {
        return nice(&["npm", "test", "--silent"], 20);
    }
    if dir.join("pyproject.toml").is_file() || dir.join("tests").is_dir() {
        return nice(&["python3", "-m", "pytest", "-q", "-x"], 20);
    }
    Ok(Tests::NoRunner)
}

fn prompt(task: &Task, repo: &str, branch: &str, count: usize, list: &str) -> String {
    let mut p = format!("Repository {repo}, Branch {branch}. Dein Arbeitsordner ist ein eigener Klon davon. Prüfe diese {count} Commits (git show HASH):
{list}

Regeln:
1. Suche echte Fehler in den geänderten Zeilen und ihrem direkten Umfeld: Absturz, falsche Logik, Sicherheitslücke, kaputter Test, Doku widerspricht Code.
2. Behebe nur kleine, sichere Fehler: höchstens {MAX_LINES_PER_FIX} geänderte Zeilen je Fix, keine öffentliche API ändern. Triangle Protocol (core/src/triangle), Projekt-Graphen, Subgraphen und Sparmechanismen nur bei Absturz, Datenverlust oder Sicherheitslücke anfassen.
3. Führe nach jedem Fix die passenden Tests aus (gezielt, nicht die ganze Suite).
4. Kein git commit, push, stash, checkout oder reset. Penelope übernimmt Commit und Pull Request.
5. Schreibe zum Schluss .guardian/report.json: {{\"findings\":[{{\"severity\":\"high|medium|low\",\"file\":\"pfad\",\"line\":1,\"summary\":\"ein Satz\",\"fixed\":true}}],\"tests\":\"welcher Test, Ergebnis\"}}. Keine Funde: leere Liste. Wird das Schreiben abgelehnt, setze dasselbe JSON ans Ende deiner Antwort.");
    if !task.prompt.is_empty() {
        p.push_str(&format!("\n\nZusätzliche Regeln der Person:\n{}", task.prompt));
    }
    p
}

/// The first words of the answer, for a report that says why a review failed.
fn said(answer: &str) -> String {
    let words: String = answer.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
    if words.is_empty() { words } else { format!(" The Blob said: {}", words) }
}

/// The last object with `findings` in the answer of the Blob.
fn report_in(answer: &str) -> Option<Value> {
    answer.rmatch_indices('{').take(2000).find_map(|(i, _)| {
        serde_json::Deserializer::from_str(&answer[i..]).into_iter::<Value>().next()?.ok().filter(|v| v["findings"].is_array())
    })
}

/// (all findings, fixed ones, one line each for the worst eight). Commit text is outside text, so the gate may keep the
/// Blob from writing the file: then the same report in its answer counts, and without one its words say why.
fn read_report(path: &Path, answer: &str) -> Result<(u64, u64, Vec<String>), String> {
    let r = match report_file(path) {
        Ok(r) => r,
        Err(e) => report_in(answer).ok_or_else(|| format!("{}.{}", e, said(answer)))?,
    };
    let mut found = r["findings"].as_array().cloned().unwrap_or_default();
    let rank = |v: &Value| match v["severity"].as_str() { Some("high") => 0, Some("medium") => 1, Some("low") => 2, _ => 3 };
    found.sort_by_key(rank);
    let fixed = found.iter().filter(|x| x["fixed"] == true).count() as u64;
    let lines = found.iter().take(8).map(|x| {
        format!("[{}] {}:{} {}{}", x["severity"].as_str().unwrap_or("?"), x["file"].as_str().unwrap_or("?"), x["line"], x["summary"].as_str().unwrap_or(""),
                if x["fixed"] == true { " (fixed)" } else { "" }).chars().take(400).collect()
    }).collect();
    Ok((found.len() as u64, fixed, lines))
}

fn report_file(path: &Path) -> Result<Value, String> {
    let meta = fs::symlink_metadata(path).map_err(|_| "the review wrote no .guardian/report.json".to_string())?;
    if !meta.is_file() || meta.len() > 256 * 1024 {
        return Err("the review report is not a plain file".to_string());
    }
    serde_json::from_str(&fs::read_to_string(path).map_err(|e| e.to_string())?).map_err(|e| format!("the review report is unreadable: {}", e))
}

/// Ok(None): nothing new. Ok(Some(line)): what happened with this repository.
#[allow(clippy::too_many_arguments)]
fn review(host: &dyn Host, ctx: &Ctx, name: &str, task: &Task, repo: &str, s: &mut TaskState, cancel: &AtomicBool, o: &mut Outcome) -> Result<Option<String>, String> {
    let lang: Lang = crate::i18n::of(&ctx.cfg);
    let (branch, head) = head_of(host, repo)?;
    let last = s.heads.get(repo).cloned().or_else(|| old_head(repo));
    let Some(last) = last else {
        s.heads.insert(repo.to_string(), head.clone());
        let h = &head[..7];
        return Ok(Some(pick(lang, format!("{}: watching from {}.", repo, h), format!("{}: ich beobachte ab {}.", repo, h), format!("{}: observando desde {}.", repo, h))));
    };
    if last == head {
        s.heads.insert(repo.to_string(), head);
        return Ok(None);
    }
    let base = home(ctx, name);
    let slug = repo.replace(['/', '\\', ':', '~'], "_");
    let dir = base.join("repos").join(&slug);
    if !dir.join(".git").is_dir() {
        fs::create_dir_all(base.join("repos")).map_err(|e| e.to_string())?;
        let target = dir.display().to_string();
        let cmd = match local_repo(repo) {
            Some(src) => Cmd::new("git", &["clone", "-q", &src.display().to_string(), &target]),
            None => Cmd::new("gh", &["repo", "clone", repo, &target, "--", "-q"]),
        };
        let x = host.exec(&cmd.within(Duration::from_secs(600)))?;
        if x.code != 0 {
            return Err(format!("clone of the repository failed: {}", x.err.trim()));
        }
    }
    let remote = format!("origin/{}", branch);
    git(host, &dir, &["fetch", "-q", "origin"])?;
    git(host, &dir, &["checkout", "-q", "-f", "-B", "guardian/review", &remote])?;
    git(host, &dir, &["clean", "-q", "-fdx", "-e", ".penelope/", "-e", ".guardian/", "-e", "target/", "-e", "node_modules/", "-e", ".venv/"])?;
    // After a force push the last reviewed commit is gone: then only the newest commit is reviewed.
    let range = if git(host, &dir, &["merge-base", "--is-ancestor", &last, &head]).is_ok() { format!("{}..{}", last, head) } else { format!("{}~1..{}", head, head) };
    let shown = format!("{}..{}", &last[..7.min(last.len())], &head[..7]);
    let log = git(host, &dir, &["log", "--format=%H\t%h %an: %s", &range])?;
    // The guardian's own commits start no new round.
    let commits: Vec<&str> = log.lines().filter_map(|l| l.split_once('\t')).map(|(_, rest)| rest)
        .filter(|l| !l.split_once(' ').is_some_and(|(_, r)| r.starts_with(&format!("{}:", BOT_NAME)))).take(task.max_commits.max(1)).collect();
    if commits.is_empty() {
        s.heads.insert(repo.to_string(), head);
        return Ok(None);
    }
    let _ = fs::create_dir_all(dir.join(".guardian"));
    let exclude = dir.join(".git").join("info").join("exclude");
    let had = fs::read_to_string(&exclude).unwrap_or_default();
    if !had.lines().any(|l| l == ".guardian/") {
        let _ = fs::create_dir_all(dir.join(".git").join("info"));
        let _ = fs::write(&exclude, format!("{}\n.penelope/\n.guardian/\n", had));
    }
    let report_file = dir.join(".guardian").join("report.json");
    let _ = fs::remove_file(&report_file);
    let list = commits.iter().map(|c| format!("- {}", c)).collect::<Vec<_>>().join("\n");
    o.steps.push(Step { text: format!("{}: {} commits {}", repo, commits.len(), shown), ok: true });
    let turn = host.turn(ctx, &TurnAsk { name, prompt: &prompt(task, repo, &branch, commits.len(), &list), workspace: Some(&dir), outside: Some("commit text of a watched repository") }, cancel)?;
    o.eur += turn.eur;
    // A paid review is not repeated, whatever fails after it: the report says what failed.
    s.heads.insert(repo.to_string(), head.clone());
    // Without one tool call that worked nothing was read: an empty list of findings would be a false all-clear.
    let looked = turn.steps.iter().any(|s| s.ok);
    o.steps.extend(turn.steps);
    if !looked {
        return Err(format!("not reviewed, no tool call of the Blob worked.{}", said(&turn.text)));
    }
    let (found, mut fixed, details) = read_report(&report_file, &turn.text)?;

    git(host, &dir, &["add", "-A"])?;
    let numstat = git(host, &dir, &["diff", "--cached", "--numstat"])?;
    let changed: Vec<String> = numstat.lines().filter_map(|l| l.split('\t').nth(2).map(String::from)).collect();
    let size: u64 = numstat.lines().map(|l| l.split('\t').take(2).map(|n| n.parse::<u64>().unwrap_or(MAX_LINES_PER_FIX + 1)).max().unwrap_or(0)).sum();
    let discard = |host: &dyn Host| -> Result<(), String> {
        git(host, &dir, &["reset", "-q", "--hard"])?;
        git(host, &dir, &["clean", "-q", "-fd", "-e", ".penelope/", "-e", ".guardian/"]).map(|_| ())
    };
    let mut kept = !changed.is_empty();
    let mut tests = pick(lang, "no change, no tests needed", "keine Änderung, keine Tests nötig", "sin cambios, sin pruebas").to_string();
    if kept && size > MAX_LINES_PER_FIX * fixed.max(1) {
        discard(host)?;
        kept = false;
        tests = pick(lang, format!("fix too large ({} lines), discarded", size), format!("Fix zu groß ({} Zeilen), verworfen", size), format!("corrección demasiado grande ({} líneas), descartada", size));
        o.steps.push(Step { text: tests.clone(), ok: false });
    }
    if kept {
        match run_tests(host, &dir, &base.join("target").join(&slug), task, &changed)? {
            Tests::Green(line) => tests = pick(lang, format!("green {}", line), format!("grün {}", line), format!("en verde {}", line)),
            Tests::NoRunner => tests = pick(lang, "no test runner, fix untested", "kein Test-Runner, Fix ungetestet", "sin ejecutor de pruebas, corrección sin probar").to_string(),
            Tests::Red(code) => {
                discard(host)?;
                kept = false;
                tests = pick(lang, format!("red (code {}), fix discarded", code), format!("rot (Code {}), Fix verworfen", code), format!("en rojo (código {}), descartada", code));
            }
        }
        o.steps.push(Step { text: format!("Tests: {}", tests), ok: kept });
    }
    if !kept {
        fixed = 0;
    }
    if kept {
        let fix_branch = format!("guardian/{}", &head[..7]);
        if fix_branch == branch {
            return Err("the fix branch is the default branch".to_string());
        }
        git(host, &dir, &["checkout", "-q", "-B", &fix_branch])?;
        let email = match local_repo(repo) {
            Some(_) => "guardian@localhost".to_string(),
            None => format!("{}+{}@users.noreply.github.com", gh(host, &["api", "user", "--jq", ".id"])?, gh(host, &["api", "user", "--jq", ".login"])?),
        };
        let title = format!("guardian: {} fix(es) for {}", fixed, shown);
        git(host, &dir, &["-c", &format!("user.name={}", BOT_NAME), "-c", &format!("user.email={}", email), "commit", "-q", "-m", &title, "-m", &details.join("\n")])?;
        git(host, &dir, &["push", "-q", "-f", "origin", &fix_branch])?;
        o.steps.push(Step { text: format!("push {}", fix_branch), ok: true });
        if local_repo(repo).is_none() {
            let mut pr = gh(host, &["pr", "list", "-R", repo, "--head", &fix_branch, "--json", "url", "--jq", ".[0].url"])?;
            if pr.is_empty() || pr == "null" {
                let body = format!("Automatic review of {} commits ({}).\n\n{}\n\nTests (run by Penelope): {}\n", commits.len(), shown, details.join("\n"), tests);
                pr = gh(host, &["pr", "create", "-R", repo, "--base", &branch, "--head", &fix_branch, "--title", &title, "--body", &body])?;
            }
            o.prs.push(pr.clone());
        }
    }
    let n = commits.len();
    let mut line = pick(lang, format!("{}: {} commit(s) {}: {} finding(s), {} fixed. Tests: {}", repo, n, shown, found, fixed, tests),
                        format!("{}: {} Commit(s) {}: {} Fund(e), {} behoben. Tests: {}", repo, n, shown, found, fixed, tests),
                        format!("{}: {} commit(s) {}: {} hallazgo(s), {} corregido(s). Pruebas: {}", repo, n, shown, found, fixed, tests));
    for d in details {
        line.push_str(&format!("\n- {}", d));
    }
    Ok(Some(line))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use crate::blobtasks::{run_program, Exit, TurnOut};
    use std::sync::{Arc, Mutex};

    /// Real git on local repositories; the review turn writes `fix` into the clone and a report.
    struct Review {
        fix: Mutex<String>,
        workspaces: Mutex<Vec<PathBuf>>,
        /// Every tool call of the turn was refused.
        blind: AtomicBool,
    }

    impl Host for Review {
        fn turn(&self, _: &Ctx, ask: &TurnAsk, _: &AtomicBool) -> Result<TurnOut, String> {
            let dir = ask.workspace.expect("a review works in its own clone").to_path_buf();
            assert!(ask.outside.is_some(), "commit text is outside text");
            fs::write(dir.join("app.txt"), self.fix.lock().unwrap().as_str()).unwrap();
            fs::write(dir.join(".guardian/report.json"), r#"{"findings":[{"severity":"high","file":"app.txt","line":1,"summary":"wrong","fixed":true}]}"#).unwrap();
            self.workspaces.lock().unwrap().push(dir);
            Ok(TurnOut { text: "{\"findings\":[]}".into(), steps: vec![Step { text: "run git show".into(), ok: !self.blind.load(Ordering::SeqCst) }], ..TurnOut::default() })
        }
        fn exec(&self, cmd: &Cmd) -> Result<Exit, String> {
            assert_eq!(cmd.program == "gh", false, "a local repository needs no gh");
            run_program(cmd)
        }
        fn telegram(&self, _: &Ctx, _: &Task, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        let x = run_program(&Cmd::new("git", args).at(dir)).unwrap();
        assert_eq!(x.code, 0, "{:?} {}", args, x.err);
        x.out.trim().to_string()
    }

    fn commit(dir: &Path, text: &str) {
        fs::write(dir.join("app.txt"), text).unwrap();
        sh(dir, &["add", "-A"]);
        sh(dir, &["-c", "user.name=ann", "-c", "user.email=a@b", "commit", "-q", "-m", "change"]);
    }

    #[test]
    fn a_report_the_gate_kept_out_of_the_file_is_read_from_the_answer() {
        let none = std::env::temp_dir().join(format!("penelope-no-report-{}", std::process::id())).join("report.json");
        let answer = "Nicht geschrieben (DRY RUN).\n```json\n{\"findings\":[{\"severity\":\"low\",\"file\":\"a.rs\",\"line\":3,\"summary\":\"{odd}\",\"fixed\":false}],\"tests\":\"none\"}\n```\nEnde.";
        let (found, fixed, lines) = read_report(&none, answer).unwrap();
        assert_eq!((found, fixed), (1, 0));
        assert_eq!(lines, vec!["[low] a.rs:3 {odd}"]);
        assert_eq!(read_report(&none, "{\"findings\":[]}").unwrap().0, 0);
        let e = read_report(&none, "Der Ordner fehlt mir.").unwrap_err();
        assert!(e.contains("no .guardian/report.json") && e.contains("Der Ordner fehlt mir."), "{e}");
    }

    #[test]
    fn the_old_timer_is_seen_and_switched_off_only_by_the_call() {
        let home = std::env::temp_dir().join(format!("penelope-oldtimer-{}", std::process::id()));
        let wants = home.join("systemd/user/timers.target.wants");
        fs::create_dir_all(&wants).unwrap();
        assert!(old_timer(&home).is_none());
        fs::write(wants.join(OLD_TIMER), "").unwrap();
        let host = crate::blobtasks::tests::Fake::default();
        assert!(old_timer(&home).is_some());
        assert!(host.ran.lock().unwrap().is_empty(), "looking changes nothing");
        disable_old_timer(&host).unwrap();
        assert_eq!(*host.ran.lock().unwrap(), vec!["systemctl --user disable --now code-guardian.timer"]);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_green_small_fix_goes_to_its_own_branch_and_a_red_or_large_one_is_dropped() {
        let (root, mut ctx) = crate::blobtasks::tests::blob("guardian", "nobody");
        ctx.cfg["_guardian_home"] = json!(root.join("g").display().to_string());
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        sh(&src, &["init", "-q", "-b", "main"]);
        commit(&src, "good\n");
        let repo = src.display().to_string();
        create(&ctx, "guard", Task { repos: vec![repo.clone()], 
            test_cmd: "grep -q fixed app.txt && case \"$PENELOPE_HOME\" in */review-home) true;; *) exit 9;; esac".into(), ..Default::default() }, 1).unwrap();
        assert_eq!(crate::agents::load(&ctx, "guard").unwrap().budget_period, "daily");
        let host = Review { fix: Mutex::new("fixed\n".into()), workspaces: Default::default(), blind: AtomicBool::new(false) };
        let stop = Arc::new(AtomicBool::new(false));
        let item = crate::blobtasks::run(&host, &ctx, "guard", "t1", 1000, stop.clone()).unwrap();
        assert!(item["text"].as_str().unwrap().contains("ich beobachte ab"), "{item}");
        assert!(host.workspaces.lock().unwrap().is_empty());

        commit(&src, "bad\n");
        let main = sh(&src, &["rev-parse", "main"]);
        let item = crate::blobtasks::run(&host, &ctx, "guard", "t1", 2000, stop.clone()).unwrap();
        assert!(item["text"].as_str().unwrap().contains("1 Fund(e), 1 behoben. Tests: grün"), "{item}");
        let branch = format!("guardian/{}", &main[..7]);
        assert_eq!(sh(&src, &["show", &format!("{branch}:app.txt")]), "fixed");
        assert_eq!(sh(&src, &["rev-parse", "main"]), main, "the default branch is never pushed to");
        assert!(host.workspaces.lock().unwrap()[0].starts_with(root.join("g")), "the review works in its own clone");

        commit(&src, "worse\n");
        *host.fix.lock().unwrap() = "still broken\n".into();
        let head = sh(&src, &["rev-parse", "main"]);
        let item = crate::blobtasks::run(&host, &ctx, "guard", "t1", 3000, stop.clone()).unwrap();
        assert!(item["text"].as_str().unwrap().contains("rot (Code 1), Fix verworfen"), "{item}");
        assert!(run_program(&Cmd::new("git", &["rev-parse", "--verify", &format!("guardian/{}", &head[..7])]).at(&src)).unwrap().code != 0);

        commit(&src, "again\n");
        *host.fix.lock().unwrap() = "fixed\n".repeat(31);
        let item = crate::blobtasks::run(&host, &ctx, "guard", "t1", 4000, stop.clone()).unwrap();
        assert!(item["text"].as_str().unwrap().contains("zu groß"), "{item}");

        commit(&src, "unseen\n");
        host.blind.store(true, Ordering::SeqCst);
        let item = crate::blobtasks::run(&host, &ctx, "guard", "t1", 5000, stop).unwrap();
        assert!(item["error"]["cause"].as_str().unwrap().contains("not reviewed"), "an unread commit is no all-clear: {item}");
        fs::remove_dir_all(root).unwrap();
    }
}
