//! The end of a Triangle build: the small worker finishes the pipeline's files with tools, the orchestrator reviews.
//!
//! On the new-build benchmark of 17./18.12.2026 the orchestrator itself finished every pipeline answer: it read the
//! files, wrote the tests and rewrote most modules. That cost 1.151 EUR per round on Sonnet against 0.053 EUR for the
//! Haiku slots. Here the worker model runs the tool loop (read, edit, write tests, run them) and the orchestrator only
//! reads the files once and answers with a verdict. The orchestrator works on the files itself only after the worker
//! failed two reviews.

use super::proof::Proof;
use serde_json::Value;
use std::path::Path;

/// Characters of one file in the review snapshot.
const FILE_CHARS: usize = 24_000;
/// Characters of the whole review snapshot.
const SNAPSHOT_CHARS: usize = 90_000;
/// Issues the review may name. More than this means the worker should start over on the module anyway.
const MAX_ISSUES: usize = 8;

/// One rule of the task that a file breaks, as the review names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub file: String,
    pub rule: String,
    pub fix: String,
}

/// What the review said: no issue means the worker's files are accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub issues: Vec<Issue>,
}

impl Verdict {
    pub fn ok(&self) -> bool {
        self.issues.is_empty()
    }
}

/// The three model calls of the finish step. `worker` and `lead` run a tool loop in the task folder, `review` is a
/// single call without tools.
pub struct Steps<'a> {
    pub worker: &'a mut dyn FnMut(&str) -> Result<String, String>,
    pub review: &'a mut dyn FnMut(&str, &str) -> Result<String, String>,
    pub lead: &'a mut dyn FnMut(&str) -> Result<String, String>,
    /// The worker's tests and mutants in a copy of the task folder, no model call. `None` keeps the full review.
    pub proof: &'a mut dyn FnMut() -> Option<Proof>,
}

/// Who wrote the final files, for the run record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finisher {
    Worker,
    WorkerAfterReview,
    /// The review gave no readable verdict twice: the worker's files stand unchecked.
    Unreviewed,
    /// The worker's tests passed and failed on every mutant, without a rule check: no review call.
    Proven,
    /// As `Proven`, and the rule check found a test for every rule of the task.
    RulesChecked,
    /// The worker's tests passed on the second pass with mutants left: no second review and no lead.
    TestsPass,
    Lead,
}

/// Runs the finish step: worker, evidence, review, at most one more worker pass with the issues, then the lead on the
/// issues that are left. Failing tests go back to the worker without a review. Tests that pass and catch every mutant
/// get one short rule check (task against test names) on the first pass and then end the step without a review; a rule
/// without a test goes back to the worker once. Tests that pass on the second pass end the step without review or lead. Otherwise the review reads the tests and an outline of the code, or the whole folder
/// from `snapshot` when there is no evidence. A stopped worker ends the step: the person pressed stop, so no other
/// model starts.
pub fn finish(
    task: &str,
    note: &str,
    snapshot: &dyn Fn() -> String,
    steps: Steps<'_>,
) -> (Result<String, String>, Finisher) {
    let mut issues: Vec<Issue> = Vec::new();
    let mut tested_first = false;
    for pass in 0..2 {
        let answer = (steps.worker)(&worker_prompt(task, note, &issues));
        let text = match &answer {
            Ok(t) => t.clone(),
            Err(e) if e == "stopped" => return (answer, Finisher::Worker),
            // The worker's tool loop failed: the lead takes over with the issues so far, or with the pipeline's note.
            Err(_) => break,
        };
        let proof = (steps.proof)();
        if pass == 0 {
            tested_first = matches!(&proof, Some(p) if p.passed);
        }
        let (system, prompt) = match &proof {
            Some(p) if !p.passed => {
                issues = vec![Issue {
                    file: "tests".into(),
                    rule: "The tests fail.".into(),
                    fix: format!("Make the code follow the task so the tests pass. Test output:\n{}", p.output),
                }];
                continue;
            }
            // Tests that catch every mutant can still miss a rule of the task (nb-router, 18.12.2026: 2 of 18 proven runs
            // failed the hidden check). On the first pass one short call compares the rules with the test names.
            Some(p) if p.proven() && (pass > 0 || test_lines(&p.review_files).is_empty()) => return (answer, Finisher::Proven),
            // Green tests on the second pass end the step when the first pass had green tests too, so the review only
            // asked for tests. The lead only added tests here and changed no code in 8 of 8 runs (twp6 and twp7,
            // 18.12.2026), at about 0,12 EUR each. After a file review the issues may be code bugs: the review stays.
            Some(_) if pass > 0 && tested_first => return (answer, Finisher::TestsPass),
            Some(p) if p.proven() => match review_twice(&mut *steps.review, RULES_SYSTEM, &rules_prompt(task, &p.review_files)) {
                Some(v) if !v.ok() => {
                    issues = v.issues;
                    continue;
                }
                Some(_) => return (answer, Finisher::RulesChecked),
                None => return (answer, Finisher::Proven),
            },
            Some(p) => (REVIEW_TESTS_SYSTEM, review_tests_prompt(task, p, &text)),
            None => (REVIEW_SYSTEM, review_prompt(task, &snapshot(), &text)),
        };
        let Some(verdict) = review_twice(&mut *steps.review, system, &prompt) else {
            return (answer, Finisher::Unreviewed);
        };
        if verdict.ok() {
            return (answer, if pass == 0 { Finisher::Worker } else { Finisher::WorkerAfterReview });
        }
        issues = verdict.issues;
    }
    let prompt = if issues.is_empty() { format!("{task}\n\n{note}") } else { lead_prompt(task, &issues) };
    ((steps.lead)(&prompt), Finisher::Lead)
}

/// One review, repeated once when the call fails or the answer holds no readable verdict.
fn review_twice(review: &mut dyn FnMut(&str, &str) -> Result<String, String>, system: &str, prompt: &str) -> Option<Verdict> {
    (0..2).find_map(|_| review(system, prompt).ok().and_then(|raw| parse_verdict(&raw)))
}

/// The worker's task: the whole task, the pipeline's note and, on the second pass, the issues of the review.
pub fn worker_prompt(task: &str, note: &str, issues: &[Issue]) -> String {
    let mut p = format!(
        "{task}\n\n{note}\n\nCreate every file the task names that does not exist yet. Change existing files with small \
         edits; rewrite a file only when most of it breaks the task. Run the tests you wrote until they pass. End with \
         the files you changed, the test command and its result."
    );
    if !issues.is_empty() {
        p.push_str("\n\nA review of the files against the task found these problems. Fix each one, then run the tests again:\n");
        p.push_str(&issue_list(issues));
    }
    p
}

/// The lead's task after two failed reviews: only the issues that are left, fixed with small edits.
pub fn lead_prompt(task: &str, issues: &[Issue]) -> String {
    format!(
        "{task}\n\nA smaller model built the files in the task folder. A review found that these problems are left:\n{}\n\
         Fix exactly these problems with small edits and run the tests. Do not rewrite files that work.",
        issue_list(issues)
    )
}

fn issue_list(issues: &[Issue]) -> String {
    issues
        .iter()
        .map(|i| format!("- `{}`: {} Fix: {}", i.file, i.rule, i.fix))
        .collect::<Vec<_>>()
        .join("\n")
}

pub const REVIEW_SYSTEM: &str = "You review files a smaller model wrote against a task. You have no tools. Answer with \
one JSON object and nothing else: {\"issues\":[{\"file\":\"path\",\"rule\":\"the rule of the task that is broken, quoted\",\
\"fix\":\"what to change, one sentence\"}]}. Name only breaks of explicit rules of the task: a missing file, a wrong \
name, format, error type, message, exit code, order or edge case, or a missing test file the task asks for. Do not name \
style, naming taste or untested ideas. An empty list means the files follow the task.";

pub const REVIEW_TESTS_SYSTEM: &str = "You check the tests a smaller model wrote against a task. You have no tools. The \
tests pass. You see the test files in full and only an outline of the code. Answer with one JSON object and nothing \
else: {\"issues\":[{\"file\":\"path\",\"rule\":\"the rule of the task, quoted\",\"fix\":\"the test to add or correct, one \
sentence\"}]}. Name an issue for each explicit rule of the task that no test checks or that a test checks with a wrong \
expected value: names, formats, error types, messages, exit codes, order, edge cases. Name a missing file or name from \
the outline. A surviving mutant is a change to the code that no test noticed; name it only when a rule of the task \
decides that line. Do not name style or rules the task does not state. An empty list means the tests check the task.";

pub const RULES_SYSTEM: &str = "You compare a task with the tests a smaller model wrote. You have no tools. You see \
each test as its name and first line. Go through the explicit rules of the task one by one: names, formats, error \
types, messages, exit codes, order, edge cases. For each rule decide whether one of the tests checks it. Answer with one \
JSON object and nothing else: {\"issues\":[{\"file\":\"tests\",\"rule\":\"the rule of the task, quoted\",\"fix\":\"the \
test to add, one sentence\"}]}, one entry per rule that no test checks. Do not name style or rules the task does not \
state. An empty list means every rule has a test.";

/// The input of the rule check: the task and one line per test, its `def` line and the first line of its body.
pub fn rules_prompt(task: &str, review_files: &str) -> String {
    format!("TASK:\n{task}\n\nTESTS:\n{}", test_index(review_files))
}

/// The tests of the review files as `file: def line | first check line`, one per test function.
pub fn test_index(review_files: &str) -> String {
    let out = test_lines(review_files);
    if out.is_empty() { "(no test functions found)".to_string() } else { out.join("\n") }
}

/// One line per test function in the shown test files: the whole `def` header and the first line of the body that
/// asserts or expects an error, else the first body line. Test files shown as "not shown" give no lines.
pub fn test_lines(review_files: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut file = "";
    let mut in_test = false;
    let lines: Vec<&str> = review_files.lines().collect();
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(head) = line.strip_prefix("=== ") {
            in_test = head.ends_with("(test) ===");
            file = head.split(" (").next().unwrap_or(head).trim_end_matches(" ===");
            continue;
        }
        let t = line.trim_start();
        if !in_test || !(t.starts_with("def test") || t.starts_with("async def test")) {
            continue;
        }
        let mut header = t.trim_end().to_string();
        while !header.ends_with(':') && i < lines.len() && !lines[i].starts_with("=== ") && header.len() < 300 {
            header.push(' ');
            header.push_str(lines[i].trim());
            i += 1;
        }
        let body: Vec<&str> = lines[i..]
            .iter()
            .take_while(|l| !l.starts_with("=== ") && (l.trim().is_empty() || indent(l) > indent(line)))
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        let check = body
            .iter()
            .find(|l| l.starts_with("assert") || l.starts_with("self.assert") || l.contains("raises") || l.starts_with("self.fail"))
            .or(body.first())
            .copied()
            .unwrap_or("");
        let check: String = check.chars().take(160).collect();
        out.push(format!("{file}: {} | {check}", header.trim_end_matches(':')));
    }
    out
}

/// The review's input when the worker's tests pass: the task, the worker's report, the test files, an outline of the
/// code and the mutants no test noticed.
pub fn review_tests_prompt(task: &str, proof: &Proof, worker_report: &str) -> String {
    let report: String = worker_report.chars().take(2000).collect();
    let mutants = if proof.survived.is_empty() {
        format!("none of {} (too few mutants to skip this review)", proof.mutants)
    } else {
        proof
            .survived
            .iter()
            .map(|m| format!("- `{}` line {}: `{}` became `{}`", m.file, m.line, m.before, m.after))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "TASK:\n{task}\n\nWORKER REPORT:\n{report}\n\nSURVIVING MUTANTS ({} run):\n{mutants}\n\nFILES:\n{}",
        proof.mutants, proof.review_files
    )
}

/// The review's input: the task, the worker's report and the files of the task folder.
pub fn review_prompt(task: &str, snapshot: &str, worker_report: &str) -> String {
    let report: String = worker_report.chars().take(4000).collect();
    format!("TASK:\n{task}\n\nWORKER REPORT:\n{report}\n\nFILES:\n{snapshot}")
}

/// Reads the verdict from the review's answer. Text around the JSON is ignored. An answer without a JSON object that
/// holds an `issues` list gives `None`.
pub fn parse_verdict(raw: &str) -> Option<Verdict> {
    let (a, b) = (raw.find('{')?, raw.rfind('}')?);
    let v: Value = serde_json::from_str(raw.get(a..=b)?).ok()?;
    let issues = v["issues"]
        .as_array()?
        .iter()
        .filter_map(|i| {
            let file = i["file"].as_str().unwrap_or("").trim().to_string();
            let rule = i["rule"].as_str().unwrap_or("").trim().to_string();
            let fix = i["fix"].as_str().unwrap_or("").trim().to_string();
            (!rule.is_empty() || !fix.is_empty()).then_some(Issue { file, rule, fix })
        })
        .take(MAX_ISSUES)
        .collect();
    Some(Verdict { issues })
}

/// The text files of the task folder with their content, for the review. Hidden folders, caches and binary files are
/// left out; each file and the whole snapshot are cut at a fixed length.
pub fn snapshot(root: &Path) -> String {
    snapshot_of(root, &|_| true)
}

fn snapshot_of(root: &Path, shown: &dyn Fn(&str) -> bool) -> String {
    let mut files = Vec::new();
    collect_files(root, root, &mut files);
    files.sort();
    let mut out = String::new();
    for rel in files {
        if out.len() >= SNAPSHOT_CHARS {
            out.push_str("\n(more files not shown)\n");
            break;
        }
        if !shown(&rel) { continue; }
        let Ok(bytes) = std::fs::read(root.join(&rel)) else { continue };
        let Ok(text) = String::from_utf8(bytes) else { continue };
        let body: String = text.chars().take(FILE_CHARS).collect();
        let cut = if body.len() < text.len() { "\n(file cut)" } else { "" };
        out.push_str(&format!("=== {rel} ===\n{body}{cut}\n"));
    }
    out
}

/// The snapshot a reviewer gets: of the copy the build wrote, without the files a path rule keeps from models.
fn snapshot_for(ctx: &crate::config::Ctx, workdir: &Path) -> String {
    let seen = crate::triangle::swift::build_root(ctx, workdir).unwrap_or_else(|_| workdir.to_path_buf());
    snapshot_of(&seen, &|rel| !crate::triangle::swift::withheld(ctx, &seen.join(rel)))
}

pub(crate) fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || matches!(name.as_str(), "__pycache__" | "node_modules" | "target" | "venv" | "dist" | "build") {
            continue;
        }
        let path = e.path();
        if path.is_dir() {
            collect_files(root, &path, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(crate::platform::slash_path(rel));
        }
    }
}

/// Whether the weak model gets the tool loop over whole files. A local model (Ollama, 127.0.0.1, localhost) keeps
/// its place in the pipeline as slot worker. The finish step then goes to the main model as before Penelope#185,
/// because a small local model in a free tool loop costs two reviews and then the main model anyway.
pub fn weak_runs_tool_loop(weak: &serde_json::Value) -> bool {
    weak["model"].as_str().map(|m| !m.trim().is_empty()).unwrap_or(false)
        && !crate::triangle::backend::is_local_model_cfg(weak)
}

/// The finish step with real models: the weak model runs the tool loop, the main model
/// reviews in one call without tools, the main model takes over after two failed reviews. The answer
/// ends with a line that names who finished the files. `chat` runs one tool-loop turn on the model in `ctx.cfg["main"]`.
pub fn run(
    ctx: &crate::config::Ctx,
    prompt: &str,
    note: &str,
    workdir: &Path,
    chat: &dyn Fn(&crate::config::Ctx, &str) -> Result<String, String>,
) -> Result<String, String> {
    if !weak_runs_tool_loop(&ctx.cfg["weak"]) {
        return chat(ctx, &format!("{prompt}\n\n{note}")).map(|a| format!("{a}\n\nTriangle finish: main model, the weak model is local or missing."));
    }
    let mut weak_ctx = ctx.clone();
    if ctx.cfg["weak"].is_object() {
        weak_ctx.cfg["main"] = ctx.cfg["weak"].clone();
    }
    let mut worker = |p: &str| chat(&weak_ctx, p);
    let (res, by) = with_steps(ctx, prompt, note, workdir, chat, &mut worker);
    res.map(|a| format!("{a}\n\nTriangle finish: {}.", label(by)))
}

/// `finish` with the review and the lead on the main model and the proof in a copy of the folder.
fn with_steps(
    ctx: &crate::config::Ctx,
    prompt: &str,
    note: &str,
    workdir: &Path,
    chat: &dyn Fn(&crate::config::Ctx, &str) -> Result<String, String>,
    worker: &mut dyn FnMut(&str) -> Result<String, String>,
) -> (Result<String, String>, Finisher) {
    use crate::triangle::backend::{ChatMessage, CompletionRequest, HttpOpenAiBackend, LtpInferenceBackend};
    // The review runs on the main model even when the pipeline's planner slot is the weak model.
    let mut review_ctx = ctx.clone();
    review_ctx.cfg["triangle"]["slots"]["orchestrator"] = ctx.cfg["main"].clone();
    let backend = HttpOpenAiBackend::from_ctx(&review_ctx);
    let mut review = |system: &str, p: &str| {
        let req = CompletionRequest {
            role: crate::triangle::roles::TriangleRole::Orchestrator,
            system: system.to_string(),
            messages: vec![ChatMessage::user(p)],
            assistant_prefill: None,
            stop: Vec::new(),
            max_tokens: 1500,
            temperature: 0.0,
            latent_plug_id: None,
        };
        let out = backend.complete(&req);
        let (cli_in, cli_out, _) = crate::triangle::backend::book_claude_cli_usage(ctx, "review");
        // A main model on an HTTP provider reports its tokens in the response; the claude command books them above.
        if cli_in + cli_out == 0 {
            if let Ok(r) = &out {
                crate::cost::record(ctx, "review", ctx.cfg["main"]["model"].as_str().unwrap_or(""), r.in_tokens, r.out_tokens);
            }
        }
        out.map(|r| r.text)
    };
    let mut lead = |p: &str| chat(ctx, p);
    let snap = || snapshot_for(ctx, workdir);
    let mut proof = || super::proof::prove(&crate::triangle::swift::build_root(ctx, workdir).unwrap_or_else(|_| workdir.to_path_buf()));
    finish(prompt, note, &snap, Steps { worker, review: &mut review, lead: &mut lead, proof: &mut proof })
}

fn label(by: Finisher) -> &'static str {
    match by {
        Finisher::Worker => "weak model, first review clean",
        Finisher::WorkerAfterReview => "weak model, second review clean",
        Finisher::Unreviewed => "weak model, review gave no verdict twice",
        Finisher::Proven => "weak model, its tests passed and caught every mutant, no review",
        Finisher::RulesChecked => "weak model, its tests passed, caught every mutant and cover the rules of the task, no review",
        Finisher::TestsPass => "weak model, its tests passed on the second pass, no second review",
        Finisher::Lead => "main model after failed reviews or a failed worker",
    }
}

/// A whole build from the task text: one worker call writes everything, then the same evidence as in `run` decides.
/// Issues go back to a worker as one repair call. The main model works on the files only when that failed.
pub fn build(
    ctx: &crate::config::Ctx,
    prompt: &str,
    context: &str,
    workdir: &Path,
    chat: &dyn Fn(&crate::config::Ctx, &str) -> Result<String, String>,
) -> Result<String, String> {
    use crate::triangle::swift::{self, Build, Part};
    use crate::workers::{Market, Work};
    let market = Market::new(ctx, Work::Code, crate::workers::slot_choice(ctx, "telemach"));
    let mut files: Vec<String> = Vec::new();
    let mut worker = |p: &str| -> Result<String, String> {
        let again = !files.is_empty();
        let task = if again { p.to_string() } else { format!("{prompt}\n\nWrite every file the task names, and tests that cover each rule of the task.") };
        let build = Build { parts: vec![Part { task, files: files.clone() }], request: context.to_string(), check_cmd: String::new(), overwrite: again, dirs: Vec::new() };
        let res = swift::run(ctx, &market, workdir, &build);
        crate::triangle::backend::book_claude_cli_usage(ctx, "worker");
        let o = res?;
        if !again { market.outcome(crate::workers::wrong_share(&o, 1)); }
        files.extend(o.files.iter().map(|(p, _)| p.clone()));
        files.sort();
        files.dedup();
        if o.ok { Ok(swift::report(&swift::build_root(ctx, workdir)?, &market.used(), &o)) } else { Err(o.trouble) }
    };
    let (res, by) = with_steps(ctx, prompt, "", workdir, chat, &mut worker);
    res.map(|a| format!("{a}\n\nTriangle finish: {}.", label(by)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triangle::proof::Mutant;
    use std::cell::RefCell;

    #[test]
    fn a_local_or_missing_weak_model_leaves_the_finish_to_the_main_model() {
        use serde_json::json;
        assert!(weak_runs_tool_loop(&json!({"kind": "claude-cli", "model": "haiku"})));
        assert!(weak_runs_tool_loop(&json!({"kind": "anthropic", "model": "claude-haiku-5-5"})));
        assert!(!weak_runs_tool_loop(&json!({"kind": "ollama", "model": "qwen2.5-coder:1.5b"})));
        assert!(!weak_runs_tool_loop(&json!({"kind": "openai", "base_url": "http://127.0.0.1:11436/v1", "model": "telemach"})));
        assert!(!weak_runs_tool_loop(&json!({"kind": "openai", "base_url": "http://localhost:8080/v1", "model": "qwen"})));
        assert!(!weak_runs_tool_loop(&json!(null)));
        assert!(!weak_runs_tool_loop(&json!({"model": " "})));
    }

    fn run(reviews: Vec<&str>) -> (Result<String, String>, Finisher, Vec<String>) {
        let log = RefCell::new(Vec::new());
        let reviews = RefCell::new(reviews.into_iter());
        let mut worker = |p: &str| { log.borrow_mut().push(format!("worker:{}", p.contains("A review"))); Ok("w".to_string()) };
        let mut review = |_: &str, _: &str| { log.borrow_mut().push("review".into()); Ok(reviews.borrow_mut().next().unwrap().to_string()) };
        let mut lead = |p: &str| { log.borrow_mut().push(format!("lead:{}", p.contains("`a.py`"))); Ok("l".to_string()) };
        let (res, by) = finish("T", "N", &|| String::new(), Steps { worker: &mut worker, review: &mut review, lead: &mut lead, proof: &mut || None });
        (res, by, log.into_inner())
    }

    const BAD: &str = r#"{"issues":[{"file":"a.py","rule":"exit code 2","fix":"return 2"}]}"#;

    #[test]
    fn a_clean_review_accepts_the_worker_without_the_lead() {
        let (res, by, log) = run(vec![r#"{"issues":[]}"#]);
        assert_eq!((res.unwrap().as_str(), by), ("w", Finisher::Worker));
        assert_eq!(log, ["worker:false", "review"]);
    }

    #[test]
    fn one_failed_review_sends_the_issues_back_to_the_worker() {
        let (res, by, log) = run(vec![BAD, "```json\n{\"issues\": []}\n```"]);
        assert_eq!((res.unwrap().as_str(), by), ("w", Finisher::WorkerAfterReview));
        assert_eq!(log, ["worker:false", "review", "worker:true", "review"]);
    }

    #[test]
    fn two_failed_reviews_escalate_the_issues_to_the_lead() {
        let (res, by, log) = run(vec![BAD, BAD]);
        assert_eq!((res.unwrap().as_str(), by), ("l", Finisher::Lead));
        assert_eq!(log, ["worker:false", "review", "worker:true", "review", "lead:true"]);
    }

    #[test]
    fn an_unreadable_review_gives_no_verdict() {
        assert_eq!(parse_verdict("looks fine to me"), None);
        assert_eq!(parse_verdict("a } then a {"), None);
        assert_eq!(parse_verdict(r#"{"issues": [{"file": "a.py""#), None);
        assert!(parse_verdict(r#"{"issues":[]}"#).unwrap().ok());
        assert_eq!(parse_verdict(BAD).unwrap().issues[0], Issue { file: "a.py".into(), rule: "exit code 2".into(), fix: "return 2".into() });
    }

    #[test]
    fn a_review_without_verdict_is_asked_once_more_then_the_worker_stands_unreviewed() {
        let (res, by, log) = run(vec!["fine", r#"{"issues":[]}"#]);
        assert_eq!((res.unwrap().as_str(), by), ("w", Finisher::Worker));
        assert_eq!(log, ["worker:false", "review", "review"]);
        let (_, by, log) = run(vec!["fine", "still fine"]);
        assert_eq!(by, Finisher::Unreviewed);
        assert_eq!(log, ["worker:false", "review", "review"]);
    }

    fn run_with_worker(answers: Vec<Result<&str, &str>>, reviews: Vec<&str>) -> (Result<String, String>, Finisher, Vec<String>) {
        let log = RefCell::new(Vec::new());
        let answers = RefCell::new(answers.into_iter());
        let reviews = RefCell::new(reviews.into_iter());
        let mut worker = |_: &str| { log.borrow_mut().push("worker".to_string()); answers.borrow_mut().next().unwrap().map(str::to_string).map_err(str::to_string) };
        let mut review = |_: &str, _: &str| { log.borrow_mut().push("review".into()); Ok(reviews.borrow_mut().next().unwrap().to_string()) };
        let mut lead = |p: &str| { log.borrow_mut().push(format!("lead:{}", p.contains("`a.py`"))); Ok("l".to_string()) };
        let (res, by) = finish("T", "N", &|| String::new(), Steps { worker: &mut worker, review: &mut review, lead: &mut lead, proof: &mut || None });
        (res, by, log.into_inner())
    }

    #[test]
    fn a_stopped_worker_starts_no_other_model() {
        let (res, _, log) = run_with_worker(vec![Err("stopped")], vec![]);
        assert_eq!(res, Err("stopped".to_string()));
        assert_eq!(log, ["worker"]);
    }

    #[test]
    fn a_failed_second_worker_pass_gives_the_lead_the_review_issues() {
        let (res, by, log) = run_with_worker(vec![Ok("w"), Err("tool loop failed")], vec![BAD]);
        assert_eq!((res.unwrap().as_str(), by), ("l", Finisher::Lead));
        assert_eq!(log, ["worker", "review", "worker", "lead:true"]);
    }


    fn proof(passed: bool, mutants: usize, survived: usize) -> Proof {
        let m = Mutant { file: "a.py".into(), line: 3, before: "x < 1".into(), after: "x <= 1".into() };
        Proof { passed, output: "AssertionError: 2 != 3".into(), mutants, survived: vec![m; survived], review_files: "=== tests/test_a.py (test) ===\ndef test_a():\n    assert a() == 1\n=== a.py (outline) ===".into() }
    }

    fn run_with_proofs(proofs: Vec<Option<Proof>>, reviews: Vec<&str>) -> (Finisher, Vec<String>) {
        let log = RefCell::new(Vec::new());
        let proofs = RefCell::new(proofs.into_iter());
        let reviews = RefCell::new(reviews.into_iter());
        let mut worker = |p: &str| { log.borrow_mut().push(format!("worker:{}", p.contains("AssertionError"))); Ok("w".to_string()) };
        let mut review = |system: &str, p: &str| {
            let kind = if system == RULES_SYSTEM { "rules" } else if system == REVIEW_TESTS_SYSTEM && p.contains("SURVIVING MUTANTS") { "tests" } else { "files" };
            log.borrow_mut().push(format!("review:{kind}"));
            Ok(reviews.borrow_mut().next().unwrap().to_string())
        };
        let mut lead = |p: &str| { log.borrow_mut().push(format!("lead:{}", p.contains("The tests fail."))); Ok("l".to_string()) };
        let mut next = || proofs.borrow_mut().next().unwrap();
        let (_, by) = finish("T", "N", &|| String::new(), Steps { worker: &mut worker, review: &mut review, lead: &mut lead, proof: &mut next });
        (by, log.into_inner())
    }

    #[test]
    fn tests_that_catch_every_mutant_get_only_the_rule_check() {
        let (by, log) = run_with_proofs(vec![Some(proof(true, 6, 0))], vec![r#"{"issues":[]}"#]);
        assert_eq!(by, Finisher::RulesChecked);
        assert_eq!(log, ["worker:false", "review:rules"]);
        // An unreadable rule check, or no test function in the shown files, ends without the rule claim.
        let (by, log) = run_with_proofs(vec![Some(proof(true, 6, 0))], vec!["?", "?"]);
        assert_eq!((by, log.len()), (Finisher::Proven, 3));
        let mut long = proof(true, 6, 0);
        long.review_files = "=== tests/test_a.py === (not shown, test files too long)\n=== a.py (outline) ===\n".into();
        let (by, log) = run_with_proofs(vec![Some(long)], vec![]);
        assert_eq!((by, log), (Finisher::Proven, vec!["worker:false".to_string()]));
    }

    #[test]
    fn a_rule_without_a_test_goes_back_to_the_worker_once() {
        let missing = r#"{"issues":[{"file":"tests","rule":"exit code 2 on bad input","fix":"add a test for it"}]}"#;
        let (by, log) = run_with_proofs(vec![Some(proof(true, 6, 0)), Some(proof(true, 6, 0))], vec![missing]);
        assert_eq!(by, Finisher::Proven);
        // The second pass is proven without a second rule check.
        assert_eq!(log, ["worker:false", "review:rules", "worker:false"]);
    }

    #[test]
    fn the_test_index_names_each_test_with_its_first_line() {
        let files = "=== tests/test_r.py (test) ===\nimport r\n\nclass T:\n    def test_bad_input(self):\n        \"\"\"Exit code 2.\"\"\"\n        assert r.main(['x']) == 2\n=== r.py (outline) ===\ndef test_helper():\n";
        assert_eq!(test_index(files), "tests/test_r.py: def test_bad_input(self) | assert r.main(['x']) == 2");
        let multi = "=== tests/test_s.py (test) ===\nasync def test_split(\n    a, b\n):\n    r = run(a)\n    with pytest.raises(ValueError):\n        r.go(b)\ndef helper():\n    pass\n";
        assert_eq!(test_lines(multi), ["tests/test_s.py: async def test_split( a, b ) | with pytest.raises(ValueError):"]);
        let plain = "=== tests/test_t.py (test) ===\ndef test_x():\n    r = main(['x'])\n";
        assert_eq!(test_lines(plain), ["tests/test_t.py: def test_x() | r = main(['x'])"]);
        assert!(rules_prompt("T", files).starts_with("TASK:\nT\n\nTESTS:\ntests/test_r.py: def test_bad_input"));
        assert_eq!(test_index("=== a.py (outline) ===\n"), "(no test functions found)");
    }

    #[test]
    fn failing_tests_go_back_to_the_worker_without_a_review() {
        let (by, log) = run_with_proofs(vec![Some(proof(false, 0, 0)), Some(proof(true, 6, 0))], vec![]);
        assert_eq!(by, Finisher::Proven);
        // Proven on the second pass: no rule check.
        assert_eq!(log, ["worker:false", "worker:true"]);
        let (by, log) = run_with_proofs(vec![Some(proof(false, 0, 0)), Some(proof(false, 0, 0))], vec![]);
        assert_eq!(by, Finisher::Lead);
        assert_eq!(log, ["worker:false", "worker:true", "lead:true"]);
    }

    #[test]
    fn surviving_mutants_or_too_few_mutants_get_the_test_review() {
        let (by, log) = run_with_proofs(vec![Some(proof(true, 6, 2))], vec![r#"{"issues":[]}"#]);
        assert_eq!((by, log), (Finisher::Worker, vec!["worker:false".to_string(), "review:tests".into()]));
        let (_, log) = run_with_proofs(vec![Some(proof(true, 2, 0))], vec![r#"{"issues":[]}"#]);
        assert_eq!(log, ["worker:false", "review:tests"]);
        let (_, log) = run_with_proofs(vec![None], vec![r#"{"issues":[]}"#]);
        assert_eq!(log, ["worker:false", "review:files"]);
    }

    #[test]
    fn green_tests_on_the_second_pass_skip_the_second_review_and_the_lead() {
        let gap = r#"{"issues":[{"file":"tests","rule":"limit 5000","fix":"add a boundary test"}]}"#;
        let (by, log) = run_with_proofs(vec![Some(proof(true, 6, 1)), Some(proof(true, 6, 1))], vec![gap]);
        assert_eq!(by, Finisher::TestsPass);
        assert_eq!(log, ["worker:false", "review:tests", "worker:false"]);
        // Without evidence the second review and the lead stay.
        let (by, log) = run_with_proofs(vec![None, None], vec![gap, gap]);
        assert_eq!(by, Finisher::Lead);
        assert_eq!(log, ["worker:false", "review:files", "worker:false", "review:files", "lead:false"]);
        // A file review on the first pass may name a code bug: green tests on the second pass still get a review.
        let (by, log) = run_with_proofs(vec![None, Some(proof(true, 6, 1))], vec![gap, gap]);
        assert_eq!(by, Finisher::Lead);
        assert_eq!(log, ["worker:false", "review:files", "worker:false", "review:tests", "lead:false"]);
        // Failing tests on the first pass are no test review either.
        let (by, log) = run_with_proofs(vec![Some(proof(false, 0, 0)), Some(proof(true, 6, 1))], vec![r#"{"issues":[]}"#]);
        assert_eq!(by, Finisher::WorkerAfterReview);
        assert_eq!(log, ["worker:false", "worker:true", "review:tests"]);
    }

    #[test]
    fn the_test_review_lists_the_surviving_mutants() {
        let p = review_tests_prompt("T", &proof(true, 6, 1), "report");
        assert!(p.contains("SURVIVING MUTANTS (6 run):\n- `a.py` line 3: `x < 1` became `x <= 1`"));
        assert!(p.contains("FILES:\n=== tests/test_a.py (test) ==="));
        assert!(review_tests_prompt("T", &proof(true, 2, 0), "r").contains("none of 2 (too few mutants"));
    }

    #[test]
    fn the_snapshot_skips_hidden_folders_and_caches() {
        let dir = std::env::temp_dir().join(format!("tri-finish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("__pycache__")).unwrap();
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(dir.join(".git/HEAD"), "x").unwrap();
        std::fs::write(dir.join("__pycache__/a.pyc"), [0u8, 159, 146]).unwrap();
        std::fs::write(dir.join("a.py"), "print(1)").unwrap();
        std::fs::write(dir.join("tests/test_a.py"), "assert 1").unwrap();
        let s = snapshot(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(s, "=== a.py ===\nprint(1)\n=== tests/test_a.py ===\nassert 1\n");
    }

    #[test]
    fn the_review_reads_the_copy_of_the_turn_and_no_blocked_file() {
        let dir = std::env::temp_dir().join(format!("penelope-finish-seen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap().status.success(), "{:?}", args);
        std::fs::write(dir.join("a.py"), "live\n").unwrap();
        std::fs::write(dir.join("credentials.json"), "zebra-4713\n").unwrap();
        for args in [&["init", "-q"][..], &["config", "user.email", "t@example.org"], &["config", "user.name", "T"], &["add", "a.py", "credentials.json"], &["commit", "-q", "-m", "a"]] { git(args); }
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["edit_policy"] = serde_json::json!("worktree");
        ctx.cfg["_session"] = serde_json::json!("sess-f");
        let tree = crate::isolated::ensure(&ctx, Some("sess-f")).unwrap();
        std::fs::write(tree.join("a.py"), "written\n").unwrap();
        let seen = snapshot_for(&ctx, &dir);
        assert!(seen.contains("written") && !seen.contains("live"), "{}", seen);
        assert!(!seen.contains("zebra-4713"), "{}", seen);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
