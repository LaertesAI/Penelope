//! Measurements: run the same tasks under three setups and put the numbers in one table.
//!
//! A task is one line of JSONL with an id, a prompt, a setup folder and a check command. The runner copies the setup
//! folder to a scratch worktree, gives the model only that folder as its working directory, and then runs the check.
//! Three setups are measured:
//!
//! - `large`: the main model alone, through the normal chat path.
//! - `large-subagents`: the main model through `agents::run`, with one worker and one judge.
//! - `cluster`: `clusters::orchestrate` with the small profile `eval-small` (worker and validator on the weak model).
//! - `cluster-cascade`: the same cluster as profile `eval-small-cascade`. Its validator runs, and a final FAIL or a
//!   worker error reruns the failing part once on the main model with the validator's feedback.
//! - `agent-subagents`: the main model through the normal chat path. It may call `agent` and the scouts and decides
//!   itself whether to. The task text does not forbid it.
//! - `orchestrator`: the weak model as the session model. It may call the cluster tools and decides itself how many
//!   clusters to start and whether a validator part is needed. The task text does not forbid it.
//!
//! Every setup records passed checks, tokens in and out, euro from `cost.rs`, and wall time. The two last setups also
//! record how many subagents (`agent` runs and scout tasks) or clusters and parts the model started. `penelope eval` prints the
//! table and appends it to `docs/RUNS.md`. `penelope replay ID --model MODEL` runs the stored prompts again through a
//! read-only tool gate: no write, edit, run, job, screen or MCP call can happen, and no task folder or check is touched.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The setups the runner knows.
pub const SETUPS: &[&str] = &["large", "large-subagents", "cluster", "cluster-cascade", "cluster-split", "agent-subagents", "orchestrator", "triangle"];

/// The setups `--setup all` runs. The cascade and the two setups where the model decides about delegation are not part
/// of it, so `all` keeps its cost and its three comparable arms; name them to measure them.
pub const ALL_SETUPS: &[&str] = &["large", "large-subagents", "cluster"];

/// The profile the cluster setup writes. It is small on purpose: one worker, one validator, the weak model.
const CLUSTER_PROFILE: &str = "eval-small";

/// The profile of the cascade setup: `eval-small` without the one-model shortcut, so the validator gives a verdict,
/// plus `escalate_model: "main"`.
const CASCADE_PROFILE: &str = "eval-small-cascade";

/// True for the two setups that run a cluster on the weak model.
fn is_cluster_setup(setup: &str) -> bool {
    setup == "cluster" || setup == "cluster-cascade" || setup == "cluster-split"
}

/// True for the setups whose profile escalates a failed part to the main model.
fn is_cascade_setup(setup: &str) -> bool {
    setup == "cluster-cascade" || setup == "cluster-split"
}

/// True for the two setups whose model may start subagents or clusters on its own. Their task text does not carry the
/// sentence that forbids it; every other setup keeps it.
fn may_delegate(setup: &str) -> bool {
    setup == "agent-subagents" || setup == "orchestrator"
}

/// The profiles of the orchestrator setup: one weak worker without a validator, and the same worker with one. The
/// model picks one, or a built-in profile, or writes its own with `cluster_profile`. Both stay in the task folder
/// (`worktree` false) and have the limits of `eval-small`.
const ORCHESTRATOR_PROFILES: &[&str] = &["eval-worker", "eval-checked"];

/// Tools replay may call. Everything else is refused before it reaches a handler, so replay cannot run a command or
/// change a file. `run_detail` is left out because it reads logs of earlier commands, not the project.
const REPLAY_TOOLS: &[&str] = &["read", "find", "grep", "tree", "outline", "json_query"];

/// Folders the scratch copy does not take along. A task that needs git history or build output sets `"copy": false`
/// in its setup and works in the folder itself.
const COPY_SKIP: &[&str] = &[".git", "target", "node_modules", ".venv", "venv", "__pycache__", ".penelope", "dist", ".cache", ".next"];

thread_local! {
    /// The working folder of the running eval task. The tool table in `mcp.rs` uses it when a call names no cwd, so a
    /// model does not have to repeat the path in every call. Thread-local: clusters run in one thread for the eval.
    static TASK_CWD: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// True only inside a task of `penelope eval`. A workflow or an ACP session also sets the task folder, but it is no
    /// eval: its clusters keep their worktrees and its records stay readable.
    static EVAL_TASK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// True while a task of `penelope eval` runs on this thread, or in an MCP child that an eval task started.
pub fn in_eval_task() -> bool {
    EVAL_TASK.with(|f| f.get()) || std::env::var("PENELOPE_EVAL_TASK").as_deref() == Ok("1")
}

/// `with_task_cwd` for a task of `penelope eval`: the same folder, and `in_eval_task` is true inside.
pub(crate) fn with_eval_task<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
    let before = EVAL_TASK.with(|e| e.replace(true));
    let out = with_task_cwd(dir, f);
    EVAL_TASK.with(|e| e.set(before));
    out
}

/// The working folder of the eval task on this thread, or an empty string when no eval is running. An MCP server
/// child starts with `PENELOPE_TASK_CWD` when the claude command runs an eval task; that process has no thread-local.
pub fn task_cwd() -> String {
    let local = TASK_CWD.with(|d| d.borrow().as_ref().map(|p| p.to_string_lossy().to_string()).unwrap_or_default());
    if !local.is_empty() {
        return local;
    }
    std::env::var("PENELOPE_TASK_CWD").unwrap_or_default()
}

pub(crate) fn with_task_cwd<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
    let before = TASK_CWD.with(|d| d.replace(Some(dir.to_path_buf())));
    let out = f();
    TASK_CWD.with(|d| *d.borrow_mut() = before);
    out
}

/// `std::thread::spawn` that keeps the eval task folder. The folder lives in a thread-local, so a plain spawn loses it
/// and a tool call of a parallel cluster would fall back to the wrong working directory.
pub(crate) fn spawn_in_task<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> std::thread::JoinHandle<T> {
    let dir = task_cwd();
    let eval = in_eval_task();
    let slot = crate::governor::inside();
    let origin = crate::ask::thread_origin();
    std::thread::spawn(move || {
        let _slot = crate::governor::adopt(slot);
        crate::ask::adopt_origin(origin);
        if dir.is_empty() { f() } else if eval { with_eval_task(Path::new(&dir), f) } else { with_task_cwd(Path::new(&dir), f) }
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    pub id: String,
    pub prompt: String,
    /// Absolute path of the setup folder.
    pub repo: PathBuf,
    /// Folder inside `repo`, empty for the root.
    pub cwd: String,
    /// Copy the setup folder to a scratch worktree before the task. True unless the line says false.
    pub copy: bool,
    pub check: String,
    pub check_timeout_seconds: u64,
    pub max_steps: usize,
    /// A commit for a shared repo. A task with this field gets a git worktree at that commit instead of a copy.
    pub base_commit: String,
    /// True when the model must not see the check command. A task without this field shows it, so runs made before the
    /// field existed stay comparable; that default leaks the check to the model. `--hide-check` sets it for every task.
    pub hide_check: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TaskResult {
    pub id: String,
    pub passed: bool,
    pub tokens_in: u64,
    pub cache_read: u64,
    pub tokens_out: u64,
    pub eur: f64,
    pub wall_ms: u128,
    pub check_output: String,
    pub answer: String,
    pub error: String,
    /// True when a cluster of this task ran its failing parts again on the escalation model (cascade setup).
    pub escalated: bool,
    /// Subagents the model started: `agent` runs plus scout tasks. `None` for a setup that does not count them.
    pub subagents: Option<u64>,
    /// Clusters the model started, spawned children and respawns included. `None` for a setup that does not count them.
    pub clusters: Option<u64>,
    /// Parts of those clusters that ran (a part that never left the queue is not counted).
    pub parts: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct SetupResult {
    pub setup: String,
    pub run_id: String,
    pub model: String,
    pub tasks: Vec<TaskResult>,
    /// Tasks whose check command the model could read in its task text.
    pub check_shown: usize,
}

impl SetupResult {
    pub fn passed(&self) -> usize {
        self.tasks.iter().filter(|t| t.passed).count()
    }
    pub fn tokens(&self) -> (u64, u64) {
        self.tasks.iter().fold((0, 0), |(i, o), t| (i + t.tokens_in, o + t.tokens_out))
    }
    pub fn eur(&self) -> f64 {
        self.tasks.iter().map(|t| t.eur).sum()
    }
    /// The tasks whose cluster escalated.
    pub fn escalated(&self) -> usize {
        self.tasks.iter().filter(|t| t.escalated).count()
    }
    /// `N of M` for the cascade setup, `-` for a setup that cannot escalate.
    pub fn escalated_text(&self) -> String {
        if is_cascade_setup(&self.setup) { format!("{} of {}", self.escalated(), self.tasks.len()) } else { "-".to_string() }
    }
    pub fn wall_ms(&self) -> u128 {
        self.tasks.iter().map(|t| t.wall_ms).sum()
    }
    /// The subagents of all tasks, `-` for a setup that does not count them.
    pub fn subagents_text(&self) -> String {
        sum_text(self.tasks.iter().map(|t| t.subagents))
    }
    /// The clusters of all tasks with their parts, `-` for a setup that does not count them.
    pub fn clusters_text(&self) -> String {
        match (sum_text(self.tasks.iter().map(|t| t.clusters)), sum_text(self.tasks.iter().map(|t| t.parts))) {
            (c, p) if c == "-" || p == "-" => "-".to_string(),
            (c, p) => format!("{} ({} parts)", c, p),
        }
    }
}

/// The sum of the counts, or `-` when no task has one.
fn sum_text(counts: impl Iterator<Item = Option<u64>>) -> String {
    let all: Vec<u64> = counts.flatten().collect();
    if all.is_empty() { "-".to_string() } else { all.iter().sum::<u64>().to_string() }
}

/// One count for one task, or `-`.
fn count_text(count: Option<u64>) -> String {
    count.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 80 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

fn rel_cwd(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    let p = Path::new(text);
    if p.is_absolute() {
        return Err(format!("setup.cwd is relative to the setup repo, got the absolute path {}", text));
    }
    for c in p.components() {
        match c {
            Component::Normal(_) | Component::CurDir => {}
            _ => return Err(format!("setup.cwd may not leave the setup repo: {}", text)),
        }
    }
    Ok(text.to_string())
}

/// Reads a JSONL task file. A line without the fields a task needs is refused with its line number; a broken line is
/// never skipped silently, because a skipped task would make a table look better than the run was.
pub fn parse_tasks(path: &Path) -> Result<Vec<Task>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("cannot read the task file {}: {}", path.display(), e))?;
    let base = path.parent().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let mut tasks: Vec<Task> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let line_no = n + 1;
        let v: Value = serde_json::from_str(line).map_err(|e| format!("task line {} is not JSON: {}", line_no, e))?;
        let id = v["id"].as_str().unwrap_or("").trim().to_string();
        if !safe_id(&id) {
            return Err(format!("task line {}: id is 1 to 80 letters, digits, - _ or .", line_no));
        }
        if tasks.iter().any(|t| t.id == id) {
            return Err(format!("task line {}: id {} is used twice", line_no, id));
        }
        let prompt = v["prompt"].as_str().unwrap_or("").trim().to_string();
        if prompt.len() < 3 {
            return Err(format!("task line {} ({}): prompt is missing or shorter than 3 characters", line_no, id));
        }
        let setup = &v["setup"];
        let repo_text = if let Some(s) = setup.as_str() {
            s.trim()
        } else {
            setup["repo"].as_str().map(str::trim).unwrap_or("")
        };
        if repo_text.is_empty() {
            return Err(format!("task line {} ({}): setup needs a repo folder", line_no, id));
        }
        let repo = if Path::new(repo_text).is_absolute() { PathBuf::from(repo_text) } else { base.join(repo_text) };
        let repo = repo.canonicalize().unwrap_or(repo);
        if !repo.is_dir() {
            return Err(format!("task line {} ({}): setup repo {} is not a folder", line_no, id, repo.display()));
        }
        let cwd = rel_cwd(setup["cwd"].as_str().unwrap_or("")).map_err(|e| format!("task line {} ({}): {}", line_no, id, e))?;
        let copy = if setup.is_object() { setup["copy"].as_bool().unwrap_or(true) } else { true };
        let check = v["check"].as_str().unwrap_or("").trim().to_string();
        if check.is_empty() {
            return Err(format!("task line {} ({}): check command is missing", line_no, id));
        }
        let timeout = v["check_timeout_seconds"].as_u64().unwrap_or(300).clamp(1, 3600);
        let max_steps = v["max_steps"].as_u64().unwrap_or(12).clamp(1, 30) as usize;
        let base_commit = v["base_commit"].as_str().unwrap_or("").trim().to_string();
        if !base_commit.is_empty() && !base_commit.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("task line {} ({}): base_commit is not a hex commit", line_no, id));
        }
        let hide_check = v["hide_check"].as_bool().unwrap_or(false);
        tasks.push(Task { id, prompt, repo, cwd, copy, check, check_timeout_seconds: timeout, max_steps, base_commit, hide_check });
    }
    if tasks.is_empty() {
        return Err(format!("the task file {} holds no task", path.display()));
    }
    Ok(tasks)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("cannot make {}: {}", dst.display(), e))?;
    let entries = fs::read_dir(src).map_err(|e| format!("cannot read {}: {}", src.display(), e))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if COPY_SKIP.iter().any(|s| name.to_string_lossy() == *s) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let kind = match entry.file_type() {
            Ok(k) => k,
            Err(_) => continue,
        };
        if kind.is_symlink() {
            continue;              // a link may point outside the setup; the scratch copy does not follow it
        }
        if kind.is_dir() {
            copy_tree(&from, &to)?;
        } else if kind.is_file() {
            fs::copy(&from, &to).map_err(|e| format!("cannot copy {} to {}: {}", from.display(), to.display(), e))?;
            #[cfg(unix)]
            {
                if let Ok(meta) = fs::metadata(&from) {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&to, fs::Permissions::from_mode(meta.permissions().mode()));
                }
            }
        }
    }
    Ok(())
}

struct Workspace {
    dir: PathBuf,
    /// The root of the scratch copy, removed after the task. None when the task works in the setup folder itself.
    scratch: Option<PathBuf>,
    /// A git worktree at a base commit: the shared repo and the worktree folder, removed with `git worktree remove`.
    worktree: Option<(PathBuf, PathBuf)>,
}

fn prepare_workspace(ctx: &Ctx, run_id: &str, task: &Task) -> Result<Workspace, String> {
    let repo = task.repo.canonicalize().unwrap_or_else(|_| task.repo.clone());
    if !task.base_commit.is_empty() {
        let root = ctx.root.join("eval").join("work").join(safe_name(run_id)).join(safe_name(&task.id));
        let _ = fs::remove_dir_all(&root);
        if let Some(parent) = root.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("cannot make {}: {}", parent.display(), e))?;
        }
        let out = std::process::Command::new("git").arg("-C").arg(&repo)
            .args(["worktree", "add", "--detach", "--force"]).arg(&root).arg(&task.base_commit)
            .output().map_err(|e| format!("cannot start git worktree: {}", e))?;
        if !out.status.success() {
            return Err(format!("cannot make a worktree at {}: {}", task.base_commit,
                               String::from_utf8_lossy(&out.stderr).trim()));
        }
        let dir = if task.cwd.is_empty() { root.clone() } else { root.join(&task.cwd) };
        if !dir.is_dir() {
            return Err(format!("worktree has no cwd {}", dir.display()));
        }
        return Ok(Workspace { dir, scratch: None, worktree: Some((repo, root)) });
    }
    if !task.copy {
        let dir = if task.cwd.is_empty() { repo.clone() } else { repo.join(&task.cwd) };
        if !dir.is_dir() {
            return Err(format!("setup cwd {} is not a folder", dir.display()));
        }
        return Ok(Workspace { dir, scratch: None, worktree: None });
    }
    let root = ctx.root.join("eval").join("work").join(safe_name(run_id)).join(safe_name(&task.id));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).map_err(|e| format!("cannot make {}: {}", root.display(), e))?;
    copy_tree(&repo, &root)?;
    let dir = if task.cwd.is_empty() { root.clone() } else { root.join(&task.cwd) };
    if !dir.is_dir() {
        return Err(format!("copied setup has no cwd {}", dir.display()));
    }
    Ok(Workspace { dir, scratch: Some(root), worktree: None })
}

fn safe_name(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' }).collect()
}

/// True when the model reads no check command in its task text: a SWE-bench task, a task with `hide_check`, or any
/// task under `--hide-check`.
fn check_hidden(task: &Task) -> bool {
    task.hide_check || !task.base_commit.is_empty()
}

/// The prompt of one task under one setup. The check sentence depends on the task: a SWE-bench task and a task with
/// `hide_check` name no command; every other task names it, which leaks the check to the model. The last sentence
/// forbids clusters and subagents in every setup except the two where the model decides about delegation.
fn task_text(task: &Task, workdir: &Path, setup: &str) -> String {
    // A SWE-bench task must not show the check: the check applies the test patch, and the model may not read the tests.
    let check = if !task.base_commit.is_empty() {
        "The check runs the project's tests after you stop. Do not run the check yourself; the tests are not part of the working tree.".to_string()
    } else if task.hide_check {
        "A hidden check runs after you stop. You are not told what it is; make the result satisfy the task as written.".to_string()
    } else {
        format!("The check command that judges the result is `{}`.", task.check)
    };
    let tail = if setup == "cluster-split" {
        "Split the task into independent clusters when it has independent parts; use the profile eval-small-cascade for every cluster. \
Do not start a cluster or a subagent of your own beyond that."
    } else if !may_delegate(setup) {
        "Do not start a cluster or a subagent of your own; do the task here and then stop."
    } else if setup == "orchestrator" {
        "Cluster profiles for this task: eval-worker (one worker part), eval-checked (one worker part and one validator part) \
and the built-in ones; you may also write a profile with cluster_profile. Decide yourself how many clusters you need. \
When the task is done, stop."
    } else {
        "Decide yourself whether a subagent helps. When the task is done, stop."
    };
    format!("This is an automated evaluation task. The project is at {}. Ignore any other working directory named in \
your system prompt; for this task it is {}. Work only inside that folder. The file and run tools use it as their \
working directory; if you set cwd, use that path. {} {}\n\nTask: {}",
            workdir.display(), workdir.display(), check, tail, task.prompt)
}

/// The source folder a task check reaches as `$PENELOPE_ROOT`. The caller's environment wins. Without it, the build
/// folder is used only when it still exists, so a release binary never points a check at the path of its CI build.
fn penelope_root(from_env: Option<std::ffi::OsString>) -> Option<PathBuf> {
    penelope_root_from(from_env, Path::new(env!("CARGO_MANIFEST_DIR")).parent()?)
}

fn penelope_root_from(from_env: Option<std::ffi::OsString>, built: &Path) -> Option<PathBuf> {
    if let Some(v) = from_env.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    built.join("cli").join("Cargo.toml").is_file().then(|| built.to_path_buf())
}

#[derive(Default)]
struct CheckRun {
    passed: bool,
    output: String,
}

fn run_check(ctx: &Ctx, run_id: &str, task: &Task, dir: &Path) -> CheckRun {
    let tmp = ctx.root.join("eval").join("tmp");
    let _ = fs::create_dir_all(&tmp);
    let log = tmp.join(format!("{}-{}.log", safe_name(run_id), safe_name(&task.id)));
    let out = match fs::File::create(&log) {
        Ok(f) => f,
        Err(e) => return CheckRun { passed: false, output: format!("cannot write the check log: {}", e) },
    };
    let err = match out.try_clone() {
        Ok(f) => f,
        Err(e) => return CheckRun { passed: false, output: format!("cannot write the check log: {}", e) },
    };
    let mut cmd = crate::platform::shell(&task.check);
    if let Some(root) = penelope_root(std::env::var_os("PENELOPE_ROOT")) {
        cmd.env("PENELOPE_ROOT", root);
    }
    cmd.current_dir(dir).stdin(Stdio::null()).stdout(Stdio::from(out)).stderr(Stdio::from(err));
    // The check gets its own process group. `kill_tree` then reaches pytest and every process the check started;
    // without this, only the shell died and a hung check ran for hours (sympy-18698).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return CheckRun { passed: false, output: format!("the check command could not start: {}", e) },
    };
    let deadline = Instant::now() + Duration::from_secs(task.check_timeout_seconds);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                timed_out = true;
                let _ = crate::platform::kill_tree(child.id() as u64);
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => {
                let _ = fs::remove_file(&log);
                return CheckRun { passed: false, output: format!("the check command failed: {}", e) };
            }
        }
    };
    let output = fs::read_to_string(&log).unwrap_or_default();
    let _ = fs::remove_file(&log);
    let output: String = output.trim().chars().take(4000).collect();
    if timed_out {
        return CheckRun { passed: false, output: format!("check timed out after {} s\n{}", task.check_timeout_seconds, output) };
    }
    let passed = status.map(|s| s.success()).unwrap_or(false);
    CheckRun { passed, output }
}

fn usage_totals(ctx: &Ctx) -> (u64, u64, u64) {
    let v: Value = fs::read_to_string(ctx.root.join("usage.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"models": {}}));
    let mut total = (0u64, 0u64, 0u64);
    if let Some(models) = v["models"].as_object() {
        for e in models.values() {
            total.0 += e["in"].as_u64().unwrap_or(0);
            total.1 += e["out"].as_u64().unwrap_or(0);
            total.2 += e["cache_read"].as_u64().unwrap_or(0);
        }
    }
    total
}

/// The root config with the unattended policies, and the text to put back when the eval returns.
struct EvalConfig {
    path: PathBuf,
    before: Option<String>,
    /// The widened config before any setup changed it.
    base: Value,
    /// The settings of the caller, for a key the file leaves out.
    fallback: Value,
}

impl Drop for EvalConfig {
    fn drop(&mut self) {
        match &self.before {
            Some(text) => { let _ = fs::write(&self.path, text); }
            None => { let _ = fs::remove_file(&self.path); }
        }
        let _ = fs::remove_file(self.path.with_file_name(crate::config::EVAL_BACKUP));
    }
}

impl EvalConfig {
    /// Writes the config of one setup. The claude command reads `config.json` again in its MCP child, so the keys that
    /// let the model call `agent` or `cluster_start` must be on disk too, not only in the run context. Every setup
    /// starts from the widened base, so one setup's keys never stay for the next. `Drop` puts the old file back.
    fn apply_setup(&self, setup: &str) -> Result<(), String> {
        let mut cfg = self.base.clone();
        if may_delegate(setup) {
            delegation_config(&mut cfg, &self.fallback, setup);
        }
        // The MCP child runs telemach_code and triangle_build; it reads the slots from disk.
        if setup == "triangle" {
            triangle_config(&mut cfg);
        }
        fs::write(&self.path, serde_json::to_string_pretty(&cfg).map_err(|e| format!("cannot encode the eval config: {}", e))?)
            .map_err(|e| format!("cannot write {}: {}", self.path.display(), e))
    }
}

fn widen_eval_config(ctx: &Ctx) -> Result<EvalConfig, String> {
    let path = ctx.root.join("config.json");
    // Without this file a killed eval would leave `run_policy: all` behind; `config::load` puts the old text back.
    let backup = ctx.root.join(crate::config::EVAL_BACKUP);
    crate::config::undo_dead_eval(&ctx.root);
    if backup.exists() {
        return Err("another eval runs in this folder; wait until it ends".to_string());
    }
    let before = fs::read_to_string(&path).ok();
    let me = std::process::id();
    crate::fslock::write_atomic(&backup, json!({"pid": me, "start": crate::ask::pid_start(me), "before": before}).to_string().as_bytes())
        .map_err(|e| format!("cannot write {}: {}", backup.display(), e))?;
    let mut cfg: Value = before.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_else(|| ctx.cfg.clone());
    cfg["edit_policy"] = json!("all");
    cfg["run_policy"] = json!("all");
    cfg["gates"] = json!("sandbox");
    cfg["sandbox"] = json!("bwrap");
    fs::write(&path, serde_json::to_string_pretty(&cfg).map_err(|e| format!("cannot encode the eval config: {}", e))?)
        .map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    Ok(EvalConfig { path, before, base: cfg, fallback: ctx.cfg.clone() })
}

/// What the two delegating setups change in a config, in memory and on disk alike.
/// - Both: the permission groups `subagents` and `create` are `allow`, or a call to `agent`, `cluster_start` or
///   `cluster_profile` would be refused for a person's setting such as `ask`; nobody can answer in an unattended eval.
/// - `agent-subagents`: `delegate` is `offer` (every tool plus the scout), and the roles worker, judge and router and
///   the scout model are the main model, so the subagents of the Sonnet arm run on Sonnet and not on the weak model.
/// - `orchestrator`: the session model `main` is the weak model, so a part that names `main` stays on the weak model.
/// `fallback` supplies `main` and `weak` when the file leaves them out.
fn delegation_config(cfg: &mut Value, fallback: &Value, setup: &str) {
    let pick = |cfg: &Value, key: &str| if cfg[key].is_object() { cfg[key].clone() } else { fallback[key].clone() };
    if !cfg["permissions"].is_object() {
        cfg["permissions"] = json!({});
    }
    cfg["permissions"]["subagents"] = json!("allow");
    cfg["permissions"]["create"] = json!("allow");
    if setup == "agent-subagents" {
        let main = pick(cfg, "main");
        cfg["delegate"] = json!("offer");
        if !cfg["roles"].is_object() {
            cfg["roles"] = json!({});
        }
        for role in ["worker", "judge"] {
            cfg["roles"][role] = main.clone();
        }
        // Like large-subagents: no router call per subagent run.
        cfg["roles"]["router"] = json!(null);
        cfg["scout"] = main;
    }
    if setup == "orchestrator" {
        cfg["main"] = pick(cfg, "weak");
    }
}

/// The price table of an eval: the owner's entries for models the defaults do not know, the list prices of
/// `config::default_prices` for every model they know. The defaults win, so no setup is priced from an override.
fn list_prices(owner: &Value) -> Value {
    let mut table = owner.as_object().cloned().unwrap_or_default();
    if let Some(defaults) = crate::config::default_prices().as_object() {
        for (name, price) in defaults {
            table.insert(name.clone(), price.clone());
        }
    }
    Value::Object(table)
}

/// The Triangle setup: the main model orchestrates, the weak model fills the Telemach, Nostos and Utis slots at low
/// effort, all through the provider of the config (no local specialist). Slots the config sets itself stay.
fn triangle_config(cfg: &mut Value) {
    if !cfg["triangle"].is_object() {
        cfg["triangle"] = json!({});
    }
    if cfg["triangle"]["worker_mode"].as_str().map(str::trim).unwrap_or("").is_empty() {
        cfg["triangle"]["worker_mode"] = json!("cloud_provider");
    }
    if !cfg["triangle"]["slots"].is_object() {
        cfg["triangle"]["slots"] = json!({});
    }
    let main = cfg["main"].clone();
    let mut weak = if cfg["weak"].is_object() { cfg["weak"].clone() } else { main.clone() };
    weak["effort"] = json!("low");
    if !cfg["triangle"]["slots"]["orchestrator"].is_object() {
        cfg["triangle"]["slots"]["orchestrator"] = main;
    }
    for role in ["telemach", "nostos", "utis", "cloud-worker"] {
        if !cfg["triangle"]["slots"][role].is_object() {
            cfg["triangle"]["slots"][role] = weak.clone();
        }
    }
}

fn eval_context(ctx: &Ctx, setup: &str) -> Ctx {
    let mut run = ctx.clone();
    // An eval is unattended: a change must happen without a person at the interface. The eval folder is a scratch copy.
    run.cfg["edit_policy"] = json!("all");
    // The task's own check and the file actions need commands outside the read-only safe list. The sandbox keeps the
    // rest of the machine read-only, makes only the task folder writable and cuts the network. Both setups get the
    // same policy, so the table measures the setup and not the permission prompt.
    run.cfg["run_policy"] = json!("all");
    run.cfg["gates"] = json!("sandbox");
    run.cfg["sandbox"] = json!("bwrap");
    run.cfg["auto_learn"] = json!(false);
    run.cfg["auto_skills"] = json!(false);
    // Every search belongs to the model under test; no hidden scout on the weak model. The setup where the model may
    // use subagents is the exception (`delegation_config`). `delegate` does not gate the `agent` tool, which the lead
    // sees in every mode, and it does not gate the cluster tools.
    run.cfg["delegate"] = json!("off");
    // One price table for every setup: the list prices of `config::default_prices`. A price override in the owner's
    // config (for example 0.8/4.0 on the alias `haiku`) would price the weak arm and the main arm from different sources.
    run.cfg["prices"] = list_prices(&ctx.cfg["prices"]);
    if may_delegate(setup) {
        let fallback = ctx.cfg.clone();
        delegation_config(&mut run.cfg, &fallback, setup);
    }
    if setup == "triangle" {
        triangle_config(&mut run.cfg);
    }
    if is_cluster_setup(setup) || setup == "orchestrator" {
        // The small model gets a low thinking budget. The baseline spent 94.8 % of its output on text that was not
        // stored; this is the lever.
        if run.cfg["weak"].is_object() {
            run.cfg["weak"]["effort"] = json!("low");
        }
    }
    if setup == "large-subagents" {
        let main = run.cfg["main"].clone();
        let mut roles = run.cfg["roles"].clone();
        if !roles.is_object() {
            roles = json!({});
        }
        roles["worker"] = main.clone();
        roles["judge"] = main;
        roles["router"] = json!(null);
        run.cfg["roles"] = roles;
    }
    run
}

fn setup_model(ctx: &Ctx, setup: &str) -> String {
    let model = match setup {
        "cluster" | "cluster-cascade" | "cluster-split" | "orchestrator" => &ctx.cfg["weak"],
        _ => &ctx.cfg["main"],
    };
    model["model"].as_str().unwrap_or("?").to_string()
}

/// The profile of the cluster setup. With `cascade` it is `eval-small-cascade`: the same parts and limits, but
/// `single_model` is off, because that shortcut skips the validator and a cascade needs its verdict, and
/// `escalate_model` is `main`.
fn eval_profile(cascade: bool) -> (&'static str, Value) {
    let name = if cascade { CASCADE_PROFILE } else { CLUSTER_PROFILE };
    let mut profile = json!({
        "name": "eval-small",
        "workers": [{"name": "coder", "role": "worker", "slot": "small",
                     "model": "weak",
                     "task": "Do the task in the project. Read the project first, change only what the task needs, and report the evidence."}],
        "validator": {"name": "check", "role": "judge", "slot": "small-check",
                      "model": "weak",
                      "task": "Check the coder's evidence against the task. Answer PASS or FAIL with one reason."},
        "max_models": 2, "max_depth": 1, "max_steps": 8, "retries": 0, "single_model": true, "worktree": false
    });
    profile["name"] = json!(name);
    if cascade {
        profile["single_model"] = json!(false);
        profile["escalate_model"] = json!("main");
    }
    (name, profile)
}

fn ensure_cluster_profile(ctx: &Ctx, cascade: bool) -> Result<(), String> {
    let dir = ctx.root.join("clusters").join("profiles");
    fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
    let (name, profile) = eval_profile(cascade);
    fs::write(dir.join(format!("{}.json", name)), serde_json::to_string_pretty(&profile).unwrap())
        .map_err(|e| format!("cannot write the eval cluster profile: {}", e))
}

/// Writes `eval-worker` and `eval-checked`, the two profiles the orchestrator setup names in its task text. Both work
/// in the task folder on the weak model; the second adds a validator part.
fn ensure_orchestrator_profiles(ctx: &Ctx) -> Result<(), String> {
    let dir = ctx.root.join("clusters").join("profiles");
    fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
    for name in ORCHESTRATOR_PROFILES {
        let mut profile = json!({
            "name": name,
            "workers": [{"name": "coder", "role": "worker", "slot": "small", "model": "weak",
                         "task": "Do the task in the project. Read the project first, change only what the task needs, and report the evidence."}],
            "max_models": 2, "max_depth": 1, "max_steps": 8, "retries": 0, "worktree": false
        });
        if *name == "eval-checked" {
            profile["validator"] = json!({"name": "check", "role": "judge", "slot": "small-check", "model": "weak",
                                          "task": "Check the coder's evidence against the task. Answer PASS or FAIL with one reason."});
        }
        fs::write(dir.join(format!("{}.json", name)), serde_json::to_string_pretty(&profile).unwrap())
            .map_err(|e| format!("cannot write the eval cluster profile {}: {}", name, e))?;
    }
    Ok(())
}

/// The names of the files in the agent run folder. Every `agents::run` writes one file there when it ends.
fn agent_run_files(ctx: &Ctx) -> std::collections::HashSet<String> {
    fs::read_dir(ctx.root.join("agents").join("runs")).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect())
        .unwrap_or_default()
}

/// Scout tasks started so far, from `stats.json`: the finished ones and the failed ones.
fn scout_tasks(ctx: &Ctx) -> u64 {
    fs::read_to_string(ctx.root.join("stats.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .map(|v| v["scout"]["tasks"].as_u64().unwrap_or(0) + v["scout"]["failed"].as_u64().unwrap_or(0)).unwrap_or(0)
}

/// What the model of a delegating setup started, read from the files the run left behind. The folders are shared with
/// an MCP child of the claude command, so a call made in another process is counted too.
struct Delegation {
    agent_files: std::collections::HashSet<String>,
    scouts: u64,
    clusters: std::collections::HashSet<String>,
}

fn delegation_snapshot(ctx: &Ctx) -> Delegation {
    Delegation { agent_files: agent_run_files(ctx), scouts: scout_tasks(ctx),
                 clusters: crate::clusters::list(ctx).into_iter().map(|c| c.id).collect() }
}

/// (subagents, clusters, parts) started since `before`. The clusters are those whose id is new; a part counts when it
/// left the queue.
fn delegation_counts(ctx: &Ctx, before: &Delegation) -> (u64, u64, u64) {
    let agents = agent_run_files(ctx).difference(&before.agent_files).count() as u64;
    let subagents = agents + scout_tasks(ctx).saturating_sub(before.scouts);
    let fresh: Vec<crate::clusters::Cluster> = crate::clusters::list(ctx).into_iter().filter(|c| !before.clusters.contains(&c.id)).collect();
    let parts = fresh.iter().flat_map(|c| c.parts.iter()).filter(|p| p.state != "queued").count() as u64;
    (subagents, fresh.len() as u64, parts)
}

fn run_one(ctx: &Ctx, setup: &str, task: &Task, workdir: &Path) -> Result<String, String> {
    let prompt = task_text(task, workdir, setup);
    match setup {
        "large" | "agent-subagents" | "orchestrator" => {
            // The chat path stops after `task.max_steps` rounds of the model. It used to stop after 12 whatever the
            // task said. The key lives in the run copy of the settings only.
            let mut ctx = ctx.clone();
            ctx.cfg["_max_rounds"] = json!(task.max_steps);
            let mut chat = crate::backend::Chat::new();
            chat.turn_with(&ctx, &prompt, "", &mut |_| {})
        }
        "large-subagents" => {
            let spec = crate::agents::Spec {
                name: "eval".into(), role: "orchestrator".into(), thinking: "high".into(), goal: prompt,
                max_sub_agents: 2, max_parallel: 1, max_steps: task.max_steps.min(12), budget_eur: 0.0,
                model: String::new(), verify: true, language: "en".into(), mcp: Vec::new(),
                ..crate::agents::Spec::default()
            };
            crate::agents::run(ctx, &spec)
        }
        "cluster" => {
            crate::clusters::orchestrate(ctx, &prompt, Some(CLUSTER_PROFILE), false)
        }
        "triangle" => run_triangle(ctx, task, workdir, &prompt),
        "cluster-cascade" => {
            crate::clusters::orchestrate(ctx, &prompt, Some(CASCADE_PROFILE), false)
        }
        // No hint: the planner on the weak model splits the task into 1 to 4 clusters that run in parallel. The task
        // text tells it to use the cascade profile for every cluster, so every part is cheap and may escalate.
        "cluster-split" => {
            crate::clusters::orchestrate(ctx, &prompt, None, true)
        }
        other => Err(format!("unknown setup {} (use {})", other, SETUPS.join(", "))),
    }
}

/// The Triangle route of a Blob, without the Blob: the router picks the target from the task text. A new multi-file
/// build runs the LTP v2 pipeline, then the weak model finishes its files and the main model reviews them; a change to existing code
/// runs the orchestrator with the note that it may hand function bodies to Telemach (`telemach_code`); a tool task
/// runs on the Nostos model; everything else runs on the main model.
fn run_triangle(ctx: &Ctx, task: &Task, workdir: &Path, prompt: &str) -> Result<String, String> {
    use crate::triangle::router::{route_prompt, TriangleDispatchTarget};
    let chat = |ctx: &Ctx, text: &str| {
        let mut ctx = ctx.clone();
        ctx.cfg["_max_rounds"] = json!(task.max_steps);
        crate::backend::Chat::new().turn_with(&ctx, text, "", &mut |_| {})
    };
    let decision = route_prompt(ctx, prompt);
    match decision.target {
        TriangleDispatchTarget::TelemachLtpV2 if !crate::triangle::swift::planned(ctx) => crate::triangle::finish::build(ctx, prompt, "", workdir, &chat),
        TriangleDispatchTarget::TelemachLtpV2 => {
            if let Ok(pipe) = crate::triangle::pipeline::TrianglePipeline::open(&ctx.root.join("triangle")) {
                let backend = crate::triangle::backend::HttpOpenAiBackend::from_ctx(ctx);
                let mut ltp = crate::triangle::pipeline::LtpV2Config::default();
                ltp.slot_budget_tokens = 360;
                ltp.initial_temperature = 0.0;
                ltp.micro_repair_temperature = 0.25;
                ltp.max_local_retries = 2;
                ltp.git_checkpoints = false;
                ltp.execution_mode = crate::triangle::repair::ExecutionMode::Interactive;
                let id = format!("eval-{}-{}", task.id, now_ms());
                let run = pipe.plan_and_run_v2(&backend, workdir, &id,
                                               json!({"prompt": prompt, "workspace": workdir.display().to_string()}), &ltp);
                let model = ctx.cfg["main"]["model"].as_str().unwrap_or("").to_string();
                match &run {
                    Ok(res) => { crate::triangle::backend::book_triangle_metrics(ctx, "triangle", &model, &res.metrics); }
                    Err(_) => { crate::triangle::backend::book_claude_cli_usage(ctx, "triangle"); }
                }
                // Passed gates alone do not end the task. The weak model finishes the files with tools, the main model
                // reviews them in one call and takes over only after two failed reviews.
                // A failed plan (for example invalid JSON from a weak planner) leaves no files: the weak model builds them
                // from the task alone, under the same review.
                let note = match &run {
                    Ok(res) => crate::triangle::handoff::handoff_note(res, &workdir.display().to_string()),
                    Err(e) => format!("The Triangle pipeline wrote no files ({}). Build them from the task.", e.chars().take(200).collect::<String>()),
                };
                return crate::triangle::finish::run(ctx, prompt, &note, workdir, &chat);
            }
            chat(ctx, prompt)
        }
        TriangleDispatchTarget::NostosToolCalling => {
            let mut c = ctx.clone();
            if let Some(mut n) = decision.active_nostos_cfg.clone() {
                if n["effort"].is_null() {
                    n["effort"] = json!("low");
                }
                c.cfg["main"] = n;
            }
            chat(&c, prompt)
        }
        TriangleDispatchTarget::OrchestratorWithTelemachTool => {
            let note = format!("Triangle Orchestrator mode (folder `{}`). {}", workdir.display(), decision.reason);
            chat(ctx, &format!("{prompt}\n\n{note}"))
        }
        _ => chat(ctx, prompt),
    }
}

fn next_run_id(ctx: &Ctx, setup: &str) -> String {
    let base = now_ms();
    let dir = ctx.root.join("eval").join("runs");
    for n in 0..1000u32 {
        let id = if n == 0 { format!("{}-{}", setup, base) } else { format!("{}-{}-{}", setup, base, n) };
        if !dir.join(format!("{}.json", id)).exists() {
            return id;
        }
    }
    format!("{}-{}-{}", setup, base, std::process::id())
}

fn run_setup(ctx: &Ctx, tasks_path: &str, setup: &str, tasks: &[Task]) -> Result<SetupResult, String> {
    if !SETUPS.contains(&setup) {
        return Err(format!("unknown setup {} (use {} or all)", setup, SETUPS.join(", ")));
    }
    if is_cluster_setup(setup) {
        ensure_cluster_profile(ctx, is_cascade_setup(setup))?;
    }
    if setup == "orchestrator" {
        ensure_orchestrator_profiles(ctx)?;
    }
    // The cluster arm runs the eval-small profile: one weak worker at low effort (K9). A routing rule by the number of
    // parts (K7) needs the part count of a plan; a fixed one-worker profile would send every task to the large model.
    let route = setup;
    let run_id = next_run_id(ctx, setup);
    let run_ctx = eval_context(ctx, route);
    let model = setup_model(&run_ctx, route);
    let mut out = SetupResult { setup: setup.to_string(), run_id: run_id.clone(), model: model.clone(), tasks: Vec::new(),
                                check_shown: tasks.iter().filter(|t| !check_hidden(t)).count() };
    let mut stored: Vec<Value> = Vec::new();
    for task in tasks {
        let start = Instant::now();
        let (usage_before, eur_before) = (usage_totals(&run_ctx), crate::cost::total_eur(&run_ctx));
        let delegation_before = delegation_snapshot(&run_ctx);
        let clusters_before = &delegation_before.clusters;
        let workspace = match prepare_workspace(&run_ctx, &run_id, task) {
            Ok(w) => w,
            Err(e) => {
                out.tasks.push(TaskResult { id: task.id.clone(), error: e.clone(), wall_ms: start.elapsed().as_millis(), ..Default::default() });
                stored.push(json!({"id": task.id, "passed": false, "tokens_in": 0, "tokens_out": 0, "eur": 0.0,
                                   "wall_ms": start.elapsed().as_millis() as u64, "check_output": "", "answer": "", "error": e,
                                   "subagents": null, "clusters": null, "parts": null}));
                continue;
            }
        };
        let model_start = Instant::now();
        let answer = with_eval_task(&workspace.dir, || run_one(&run_ctx, route, task, &workspace.dir));
        // The model's own time, without the worktree and the hidden check: the number to set against another harness.
        let model_ms = model_start.elapsed().as_millis() as u64;
        let check = run_check(&run_ctx, &run_id, task, &workspace.dir);
        if let Some((repo, dir)) = &workspace.worktree {
            let _ = std::process::Command::new("git").arg("-C").arg(repo)
                .args(["worktree", "remove", "--force"]).arg(dir).output();
        }
        if let Some(scratch) = &workspace.scratch {
            let _ = fs::remove_dir_all(scratch);
        }
        let (usage_after, eur_after) = (usage_totals(&run_ctx), crate::cost::total_eur(&run_ctx));
        let mut result = TaskResult {
            id: task.id.clone(),
            passed: check.passed,
            tokens_in: usage_after.0.saturating_sub(usage_before.0),
            cache_read: usage_after.2.saturating_sub(usage_before.2),
            tokens_out: usage_after.1.saturating_sub(usage_before.1),
            eur: (eur_after - eur_before).max(0.0),
            wall_ms: start.elapsed().as_millis(),
            check_output: check.output,
            answer: String::new(),
            error: String::new(),
            // The cluster file says whether the cascade ran. Only clusters this task created count.
            escalated: crate::clusters::list(&run_ctx).iter().any(|c| c.escalated && !clusters_before.contains(&c.id)),
            subagents: None, clusters: None, parts: None,
        };
        // Tokens and euro above are the usage.json delta, and every subagent, scout and cluster part records its calls
        // there (`cost::record`), so the delegation is already inside them. The counts come from the files it left.
        // Both setups count both kinds: the Sonnet arm may start a cluster and the Haiku arm may call `agent`.
        if may_delegate(setup) {
            let (subagents, clusters, parts) = delegation_counts(&run_ctx, &delegation_before);
            result.subagents = Some(subagents);
            result.clusters = Some(clusters);
            result.parts = Some(parts);
        }
        match answer {
            Ok(text) => result.answer = text.chars().take(4000).collect(),
            Err(e) => result.error = e,
        }
        stored.push(json!({
            "id": task.id,
            "passed": result.passed,
            "tokens_in": result.tokens_in,
            "cache_read": result.cache_read,
            "tokens_out": result.tokens_out,
            "eur": result.eur,
            "wall_ms": result.wall_ms as u64,
            "model_ms": model_ms,
            "check_output": if check_hidden(task) { String::new() } else { result.check_output.clone() },
            "answer": result.answer,
            "error": result.error,
            "escalated": result.escalated,
            "subagents": result.subagents,
            "clusters": result.clusters,
            "parts": result.parts
        }));
        out.tasks.push(result);
    }
    let record = json!({
        "schema": 1,
        "id": run_id,
        "setup": setup,
        "route": route,
        "started": crate::sessions::stamp(now()),
        "tasks_path": if tasks.iter().any(check_hidden) { "" } else { tasks_path },
        "model": model,
        "dry": false,
        "prompts": tasks.iter().map(|t| if check_hidden(t) { json!({"id": t.id, "prompt": t.prompt, "check_hidden": true}) } else { json!({"id": t.id, "prompt": t.prompt, "check": t.check, "check_hidden": false}) }).collect::<Vec<_>>(),
        "results": stored
    });
    save_run(ctx, &run_id, &record)?;
    Ok(out)
}

fn save_run(ctx: &Ctx, id: &str, record: &Value) -> Result<PathBuf, String> {
    let dir = ctx.root.join("eval").join("runs");
    fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
    let path = dir.join(format!("{}.json", safe_name(id)));
    fs::write(&path, serde_json::to_string_pretty(record).unwrap()).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    Ok(path)
}

pub fn load_run(ctx: &Ctx, id: &str) -> Result<Value, String> {
    if !safe_id(id) {
        return Err(format!("{} is no eval run id", id));
    }
    let path = ctx.root.join("eval").join("runs").join(format!("{}.json", id));
    let text = fs::read_to_string(&path).map_err(|_| format!("no eval run {} under {}. Run penelope eval first, or name a run id from docs/RUNS.md.", id, path.display()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("eval run {} is not JSON: {}", id, e))?;
    Ok(v)
}

fn table(results: &[SetupResult]) -> String {
    let mut out = format!("{:<16} {:>5} {:>6} {:>11} {:>11} {:>11} {:>9} {:>8} {:>10} {:>9} {:>16}\n", "setup", "tasks", "passed", "tokens in", "cache read", "tokens out", "euro", "wall", "escalated", "subagents", "clusters");
    for r in results {
        let (tin, tout) = r.tokens();
        let tcr: u64 = r.tasks.iter().map(|t| t.cache_read).sum();
        out.push_str(&format!("{:<16} {:>5} {:>6} {:>11} {:>11} {:>11} {:>9.4} {:>7.1}s {:>10} {:>9} {:>16}\n",
                              r.setup, r.tasks.len(), r.passed(), tin, tcr, tout, r.eur(), r.wall_ms() as f64 / 1000.0, r.escalated_text(),
                              r.subagents_text(), r.clusters_text()));
    }
    out.push('\n');
    for r in results {
        for t in &r.tasks {
            let state = if t.passed { "pass" } else { "FAIL" };
            out.push_str(&format!("  {} · {}: {} · {} in / {} cache_read / {} out · {:.4} EUR · {:.1}s · escalated {} · subagents {} · clusters {} · parts {}\n",
                                  r.setup, t.id, state, t.tokens_in, t.cache_read, t.tokens_out, t.eur, t.wall_ms as f64 / 1000.0,
                                  if t.escalated { "yes" } else { "no" }, count_text(t.subagents), count_text(t.clusters), count_text(t.parts)));
            if !t.error.is_empty() {
                out.push_str(&format!("    error: {}\n", t.error.chars().take(240).collect::<String>()));
            }
            if !t.passed && !t.check_output.is_empty() {
                out.push_str(&format!("    check: {}\n", t.check_output.replace('\n', "\n           ").chars().take(500).collect::<String>()));
            }
        }
    }
    out.push_str("\nrun ids (penelope replay ID --model MODEL re-runs one read-only):\n");
    for r in results {
        out.push_str(&format!("  {:<16} {}\n", r.setup, r.run_id));
    }
    out
}

fn append_runs_doc(path: &Path, tasks_path: &str, results: &[SetupResult]) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| format!("cannot make {}: {}", parent.display(), e))?;
    }
    let mut text = if path.is_file() && fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false) {
        String::new()
    } else {
        String::from("# Penelope: real runs\n\nEvery number below comes from a command on this machine. Runs with a fake endpoint in the test suite never write here.\n")
    };
    let setups: Vec<&str> = results.iter().map(|r| r.setup.as_str()).collect();
    text.push_str(&format!("\n## Eval run {} · {}\n\n", crate::sessions::stamp(now()), setups.join(", ")));
    text.push_str(&format!("`penelope eval {} --setup {}`\n\n", tasks_path, if setups == ALL_SETUPS { "all".to_string() } else { setups.join(",") }));
    text.push_str(&format!("Tasks: `{}`. Models: {}.\n\n", tasks_path,
                           results.iter().map(|r| format!("{} = {}", r.setup, r.model)).collect::<Vec<_>>().join(", ")));
    text.push_str("| setup | tasks | passed | tokens in | cache read | tokens out | euro | wall | escalated | subagents | clusters | run id |\n|---|---|---|---|---|---|---|---|---|---|---|---|\n");
    for r in results {
        let (tin, tout) = r.tokens();
        let tcr: u64 = r.tasks.iter().map(|t| t.cache_read).sum();
        text.push_str(&format!("| {} | {} | {} | {} | {} | {} | {:.4} | {:.1}s | {} | {} | {} | `{}` |\n",
                               r.setup, r.tasks.len(), r.passed(), tin, tcr, tout, r.eur(), r.wall_ms() as f64 / 1000.0, r.escalated_text(),
                               r.subagents_text(), r.clusters_text(), r.run_id));
    }
    for r in results {
        let hidden = r.tasks.len().saturating_sub(r.check_shown);
        text.push_str(&format!("\nCheck command in the task text ({}): shown in {} of {} tasks, hidden in {}. A task without `hide_check` shows it, which leaks the check to the model.\n",
                               r.setup, r.check_shown, r.tasks.len(), hidden));
    }
    for r in results.iter().filter(|r| is_cascade_setup(&r.setup)) {
        text.push_str(&format!("\nCascade: escalated {} of {} tasks ({}); the other tasks stayed at the small-model price.\n",
                               r.escalated(), r.tasks.len(), r.setup));
    }
    text.push_str("\nPassed means the task's own check command exited 0 in the task folder. Tokens and euro are the delta of `.penelope/usage.json`\n");
    text.push_str("during the task, so every subagent, scout and cluster part the model started is inside them; euro uses one list price table for every setup (the defaults of `config.rs`, not the owner's overrides), counts cache-read tokens at 0.1 of the input price, and marks an unpriced model as 0.0000 rather than guessing.\n");
    text.push_str("`subagents` counts `agent` runs and scout tasks (failed ones too), `clusters` the clusters started and the parts that ran; both are counted in agent-subagents and orchestrator, `-` is a setup that does not count them.\n");
    text.push_str("The chat-path setups (large, agent-subagents, orchestrator) stop after the task's `max_steps` rounds of the model (default 12). Before this change they all stopped after 12 whatever the task said, so `large` runs with a smaller or larger `max_steps` are not comparable with older ones.\n");
    fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| format!("cannot open {}: {}", path.display(), e))?
        .write_all(text.as_bytes()).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    Ok(())
}

/// Options of one eval call.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// `--hide-check`: no task shows its check command to the model.
    pub hide_check: bool,
}

/// Runs the named setup (or all of them) with the default options: a task without `hide_check` shows its check command.
pub fn eval(ctx: &Ctx, tasks_path: &str, setup: &str, runs_path: Option<&Path>) -> Result<String, String> {
    eval_with(ctx, tasks_path, setup, runs_path, Options::default())
}

/// Runs the named setup (or all of them), prints a table and appends the measured table to `runs_path`.
pub fn eval_with(ctx: &Ctx, tasks_path: &str, setup: &str, runs_path: Option<&Path>, options: Options) -> Result<String, String> {
    // A Claude CLI part reads the config file again in its MCP server. The in-memory change of eval_context is not
    // enough for that process, so the unattended policies are written to the scratch root for the run and restored
    // when eval returns, also on an error. The root must be a scratch root; the sandbox keeps the machine read-only.
    let config = widen_eval_config(ctx)?;
    let mut tasks = parse_tasks(Path::new(tasks_path))?;
    if options.hide_check {
        for t in tasks.iter_mut() {
            t.hide_check = true;
        }
    }
    let list: Vec<&str> = if setup == "all" { ALL_SETUPS.to_vec() } else { vec![setup] };
    for name in &list {
        if !SETUPS.contains(name) {
            return Err(format!("unknown setup {} (use {} or all)", name, SETUPS.join(", ")));
        }
    }
    let mut results = Vec::new();
    let mut rates = String::new();
    for name in list {
        let before = crate::autoroute::counters(ctx);
        config.apply_setup(name)?;
        results.push(run_setup(ctx, tasks_path, name, &tasks)?);
        rates.push_str(&crate::autoroute::rate_line(name, before, crate::autoroute::counters(ctx)));
    }
    let mut out = format!("{} tasks in {} setup{}. No answer of a model is stored in this table; the check decides.\n\n",
                          tasks.len(), results.len(), if results.len() == 1 { "" } else { "s" });
    out.push_str(&table(&results));
    if !rates.is_empty() {
        out.push_str(&format!("\ncost mode (route auto):\n{}", rates));
    }
    if let Some(path) = runs_path {
        match append_runs_doc(path, tasks_path, &results) {
            Ok(()) => out.push_str(&format!("\nwritten: {}\n", path.display())),
            Err(e) => out.push_str(&format!("\nNOT written: {}\n", e)),
        }
    }
    Ok(out)
}

/// One stored prompt, replayed. The gate names the refused tool, so the output shows that read-only was enforced.
#[derive(Default)]
pub struct ReplayResult {
    pub id: String,
    pub answer: String,
    pub error: String,
    pub refused: Vec<String>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub eur: f64,
    pub wall_ms: u128,
}

/// The gate of replay. Only read-only tools reach the dispatcher; `run`, `write`, `edit`, `job_start`, `screen`,
/// `mcp_call`, `cluster_start` and every forged tool are refused by name before they can do anything. The scout role
/// allows the six read-only tools and `run`; the gate is what keeps `run` out.
fn replay_gate(ctx: &Ctx, refused: &RefCell<Vec<String>>, name: &str, args: &Value) -> (String, bool) {
    if !REPLAY_TOOLS.contains(&name) {
        refused.borrow_mut().push(name.to_string());
        return (format!("NOT called. replay is read-only: the tool {} is refused. Read-only tools: {}. No file, command, job or cluster was touched.",
                        name, REPLAY_TOOLS.join(", ")), false);
    }
    crate::tools::dispatch_retry(ctx, "scout", name, args)
}

fn replay_tools(ctx: &Ctx) -> Vec<Value> {
    crate::mcp::tool_specs_for(ctx, "scout").as_array().cloned().unwrap_or_default()
        .into_iter().filter(|t| REPLAY_TOOLS.contains(&t["name"].as_str().unwrap_or(""))).collect()
}

/// Re-runs the stored prompts of one eval run against `model_name`. It does not enter a task folder, run a check or
/// write an eval run. It records the token use of the replay itself, as every model call does.
pub fn replay(ctx: &Ctx, id: &str, model_name: &str) -> Result<String, String> {
    let name = model_name.trim();
    if name.is_empty() {
        return Err("replay needs --model MODEL".to_string());
    }
    let run = load_run(ctx, id)?;
    let kind = crate::llm::kind_of(&ctx.cfg["main"]).to_string();
    if !crate::llm::is_api(&kind) {
        return Err(format!("replay needs an HTTP model setting for the main role (openai or anthropic), got {}. \
The claude command cannot be held to the read-only gate from here.", kind));
    }
    let mut model = ctx.cfg["main"].clone();
    model["model"] = json!(name);
    let prompts = run["prompts"].as_array().cloned().ok_or_else(|| format!("eval run {} stores no prompts", id))?;
    if prompts.is_empty() {
        return Err(format!("eval run {} stores no prompt", id));
    }
    let tools = replay_tools(ctx);
    let tools_text = REPLAY_TOOLS.join(", ");
    let mut out = String::from("REPLAY IS READ-ONLY. No write, edit, run, job, screen, MCP, cluster or check call can happen. No task folder is entered.\n");
    out.push_str(&format!("run {} · model {} · {} prompt{}\n\n", id, name, prompts.len(), if prompts.len() == 1 { "" } else { "s" }));
    for p in prompts {
        let task_id = p["id"].as_str().unwrap_or("?").to_string();
        let prompt = p["prompt"].as_str().unwrap_or("").to_string();
        if prompt.trim().is_empty() {
            continue;
        }
        let start = Instant::now();
        let eur_before = crate::cost::total_eur(ctx);
        let refused = RefCell::new(Vec::new());
        let system = format!("You replay one recorded evaluation prompt for Penelope. This is a read-only replay: the only tools are {}. \
A write, edit, run, job, screen, MCP or cluster call is refused before it does anything, and no task folder is entered. \
Answer the task with facts you can read, or say what you would do. Never claim a change that you did not make.\n\nRecorded prompt:\n{}", tools_text, prompt);
        let mut history = vec![crate::llm::user_message(&prompt)];
        let mut usage = crate::llm::Usage::default();
        let answer = crate::llm::run_loop(&model, &system, &mut history, &tools, 8, None, &mut usage,
            &mut |call| replay_gate(ctx, &refused, &call.name, &call.args), &mut |_| {});
        crate::cost::record(ctx, "replay", name, usage.tokens_in, usage.tokens_out);
        let result = match answer {
            Ok(text) => ReplayResult { id: task_id.clone(), answer: text.chars().take(4000).collect(), refused: refused.into_inner(),
                                       tokens_in: usage.tokens_in, tokens_out: usage.tokens_out,
                                       eur: (crate::cost::total_eur(ctx) - eur_before).max(0.0), wall_ms: start.elapsed().as_millis(), ..Default::default() },
            Err(e) => ReplayResult { id: task_id.clone(), error: e, refused: refused.into_inner(),
                                     tokens_in: usage.tokens_in, tokens_out: usage.tokens_out,
                                     eur: (crate::cost::total_eur(ctx) - eur_before).max(0.0), wall_ms: start.elapsed().as_millis(), ..Default::default() },
        };
        out.push_str(&format!("--- {} · {} in / {} out · {:.4} EUR · {:.1}s\n",
                              result.id, result.tokens_in, result.tokens_out, result.eur, result.wall_ms as f64 / 1000.0));
        if !result.refused.is_empty() {
            out.push_str(&format!("refused: {}\n", result.refused.join(", ")));
        }
        if !result.error.is_empty() {
            out.push_str(&format!("error: {}\n", result.error));
        }
        if !result.answer.is_empty() {
            out.push_str(&answer_text(&result.answer));
            out.push('\n');
        }
    }
    Ok(out)
}

fn answer_text(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        out.push_str("  ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("penelope-eval-{}-{}-{:?}", name, std::process::id(), std::thread::current().id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn ctx(name: &str) -> (Ctx, PathBuf) {
        let d = dir(name);
        (crate::config::load(&d.join(".penelope")), d)
    }

    fn repo(d: &Path) -> PathBuf {
        let r = d.join("repo");
        fs::create_dir_all(&r).unwrap();
        fs::write(r.join("README.md"), "# task repo\n").unwrap();
        r
    }

    fn endpoint(ctx: &mut Ctx, address: &str, role: &str) {
        ctx.cfg[role] = json!({"kind": "openai", "base_url": format!("{}/v1", address), "model": "test-model"});
    }

    fn tasks(d: &Path, repo: &Path, check: &str, prompt: &str) -> PathBuf {
        let p = d.join("tasks.jsonl");
        let line = json!({"id": "one", "prompt": prompt, "setup": {"repo": repo.to_string_lossy()}, "check": check});
        fs::write(&p, format!("{}\n", line)).unwrap();
        p
    }

    fn reply(text: &str, tin: u64, tout: u64) -> (u16, String) {
        (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": text}}],
                     "usage": {"prompt_tokens": tin, "completion_tokens": tout}}).to_string())
    }

    fn tool_call(name: &str, args: Value, tin: u64, tout: u64) -> (u16, String) {
        (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_1", "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}}],
                     "usage": {"prompt_tokens": tin, "completion_tokens": tout}}).to_string())
    }

    #[test]
    fn the_task_schema_is_read_and_a_broken_line_is_refused() {
        let d = dir("schema");
        let repo = repo(&d);
        let file = tasks(&d, &repo, if cfg!(windows) { "if not exist README.md exit 1" } else { "test -f README.md" }, "Read the project.");
        let parsed = parse_tasks(&file).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "one");
        assert!(parsed[0].repo.is_dir() && parsed[0].copy && parsed[0].check_timeout_seconds == 300);
        // The example shipped in the repository reads too.
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/eval/tasks.jsonl");
        let example = parse_tasks(&example).unwrap();
        assert_eq!(example[0].id, "write-answer");
        let bad = d.join("bad.jsonl");
        fs::write(&bad, "{\"id\":\"x\",\"prompt\":\"do it\",\"setup\":{\"repo\":\".\"}}\n").unwrap();
        assert!(parse_tasks(&bad).unwrap_err().contains("check command is missing"));
        fs::write(&bad, "{\"id\":\"x\",\"prompt\":\"do it\",\"setup\":{\"repo\":\".\",\"cwd\":\"../out\"},\"check\":\"true\"}\n").unwrap();
        assert!(parse_tasks(&bad).unwrap_err().contains("may not leave"));
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_check_kills_the_grandchild_too() {
        let (ctx, d) = ctx("timeout-tree");
        let repo = repo(&d);
        let task = Task { id: "tree".into(), prompt: "Do it".into(), repo: repo.clone(),
                          cwd: String::new(), copy: false, check: "sleep 30 & echo $! > child.pid; wait".into(),
                          check_timeout_seconds: 1, max_steps: 1, base_commit: String::new(), hide_check: false };
        let run = run_check(&ctx, "tree-run", &task, &repo);
        assert!(run.output.contains("timed out"), "{}", run.output);
        let pid = fs::read_to_string(repo.join("child.pid")).unwrap().trim().to_string();
        let mut alive = true;
        for _ in 0..20 {
            alive = std::process::Command::new("kill").args(["-0", &pid]).stderr(Stdio::null()).status()
                .map(|s| s.success()).unwrap_or(false);
            if !alive { break; }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!alive, "the grandchild {} survived the timeout", pid);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_swebench_task_does_not_show_the_check_command() {        let base = Task { id: "x".into(), prompt: "Do it".into(), repo: std::path::PathBuf::from("."),
                          cwd: String::new(), copy: false, check: "python3 secret_check.py".into(),
                          check_timeout_seconds: 5, max_steps: 1, base_commit: "a".repeat(40), hide_check: false };
        let text = task_text(&base, Path::new("/tmp/x"), "large");
        assert!(!text.contains("secret_check.py"), "{}", text);
        assert!(text.contains("Do not run the check"), "{}", text);
        let file = Task { base_commit: String::new(), ..base };
        assert!(task_text(&file, Path::new("/tmp/x"), "large").contains("secret_check.py"));
    }

    #[test]
    fn a_task_with_a_base_commit_gets_a_git_worktree_at_that_commit() {
        let (ctx, d) = ctx("worktree");
        let repo = d.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q"]);
        // The Windows runners set core.autocrlf=true globally; the worktree must keep the committed bytes.
        run(&["config", "core.autocrlf", "false"]);
        fs::write(repo.join("a.txt"), "one\n").unwrap();
        run(&["add", "."]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "one"]);
        let first = String::from_utf8(std::process::Command::new("git").arg("-C").arg(&repo)
            .args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap().trim().to_string();
        fs::write(repo.join("a.txt"), "two\n").unwrap();
        run(&["add", "."]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "two"]);
        let task = Task { id: "wt".into(), prompt: "do it".into(), repo: repo.clone(), cwd: String::new(),
                          copy: false, check: "true".into(), check_timeout_seconds: 5, max_steps: 1,
                          base_commit: first, hide_check: false };
        let w = prepare_workspace(&ctx, "run", &task).unwrap();
        assert_eq!(fs::read_to_string(w.dir.join("a.txt")).unwrap(), "one\n");
        assert!(w.worktree.is_some());
        if let Some((r, dir)) = &w.worktree {
            let _ = std::process::Command::new("git").arg("-C").arg(r)
                .args(["worktree", "remove", "--force"]).arg(dir).output();
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_large_setup_runs_a_task_on_a_fake_endpoint_and_the_table_is_written() {
        let (mut ctx, d) = ctx("large");
        let repo = repo(&d);
        let check = if cfg!(windows) { "findstr /c:\"hello\" answer.txt" } else { "grep -qx hello answer.txt" };
        let file = tasks(&d, &repo, check, "Create answer.txt with the single word hello.");
        let (address, _seen) = crate::llm::fake::serve(vec![
            tool_call("write", json!({"path": "answer.txt", "text": "hello\n"}), 100, 10),
            reply("created answer.txt", 120, 5),
        ]);
        endpoint(&mut ctx, &address, "main");
        ctx.cfg["prices"] = json!({"test-model": [1.0, 2.0]});
        ctx.cfg["eur_per_usd"] = json!(0.92);
        let runs = d.join("RUNS.md");
        let text = eval(&ctx, file.to_str().unwrap(), "large", Some(&runs)).unwrap();
        assert!(text.contains("large") && text.contains("one: pass") && text.contains("220 in / 0 cache_read / 15 out"), "{}", text);
        assert!(text.contains("large-") && text.contains("written:"), "{}", text);
        let doc = fs::read_to_string(&runs).unwrap();
        assert!(doc.contains("| large | 1 | 1 | 220 | 0 | 15 |") && doc.contains("`large-"), "{}", doc);
        // The default cwd in mcp.rs puts the write into the scratch copy, so the task check passed there.
        assert!(!d.join("answer.txt").exists());
        let run = load_run(&ctx, text.lines().find(|l| l.contains("large-")).unwrap().split_whitespace().last().unwrap()).unwrap();
        assert_eq!(run["setup"], "large");
        assert_eq!(run["results"][0]["passed"], true);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn subagents_run_one_worker_and_one_judge_on_the_same_strong_model() {
        let (mut ctx, d) = ctx("subagents");
        let repo = repo(&d);
        let file = tasks(&d, &repo, if cfg!(windows) { "if not exist README.md exit 1" } else { "test -f README.md" }, "Say what the project is.");
        let (address, seen) = crate::llm::fake::serve(vec![
            reply("plan: read the README", 10, 1),
            reply("worker read the README", 20, 2),
            reply("PASS the worker read it", 30, 3),
            reply("report done", 40, 4),
        ]);
        endpoint(&mut ctx, &address, "main");
        ctx.cfg["prices"] = json!({"test-model": [1.0, 2.0]});
        let parsed = parse_tasks(&file).unwrap();
        let result = run_setup(&ctx, file.to_str().unwrap(), "large-subagents", &parsed).unwrap();
        assert_eq!((result.passed(), result.tokens(), result.tasks[0].passed), (1, (100, 10), true));
        assert!(result.tasks[0].eur > 0.0, "{:?}", result.tasks[0]);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        let systems: Vec<String> = seen.iter().map(|s| s.body["messages"][0]["content"].as_str().unwrap_or("").to_string()).collect();
        assert!(systems.iter().any(|s| s.contains("worker of a Penelope agent run")) && systems.iter().any(|s| s.contains("judge of a Penelope agent run")), "{:?}", systems);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn both_arms_are_priced_from_the_list_table_not_from_an_owner_override() {
        let (mut ctx, d) = ctx("one-price-table");
        // The owner's config prices the alias `haiku` at 0.8/4.0 and knows a private model.
        ctx.cfg["prices"] = json!({"haiku": [0.8, 4.0], "sonnet": [3.0, 15.0], "test-model": [1.0, 2.0]});
        let large = eval_context(&ctx, "large");
        let split = eval_context(&ctx, "cluster-split");
        assert_eq!(large.cfg["prices"], split.cfg["prices"]);
        assert_eq!(large.cfg["prices"]["haiku"], json!([0.1, 0.5]));
        assert_eq!(large.cfg["prices"]["claude-sonnet-5-5"], json!([2.0, 10.0]));
        assert_eq!(large.cfg["prices"]["test-model"], json!([1.0, 2.0]), "a model the defaults do not know keeps its price");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_eval_widens_the_root_config_and_restores_it() {
        let (ctx, d) = ctx("config-guard");
        let path = ctx.root.join("config.json");
        fs::write(&path, r#"{"edit_policy":"ask","run_policy":"safe","sandbox":"off"}"#).unwrap();
        {
            let _guard = widen_eval_config(&ctx).unwrap();
            let now: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!((now["edit_policy"].as_str(), now["run_policy"].as_str(), now["sandbox"].as_str()),
                       (Some("all"), Some("all"), Some("bwrap")));
        }
        let after: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!((after["edit_policy"].as_str(), after["run_policy"].as_str(), after["sandbox"].as_str()),
                   (Some("ask"), Some("safe"), Some("off")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_cluster_eval_lowers_the_weak_effort() {
        let (mut ctx, d) = ctx("weak-effort");
        ctx.cfg["weak"]["effort"] = json!("high");
        let cluster = eval_context(&ctx, "cluster");
        assert_eq!(cluster.cfg["weak"]["effort"].as_str(), Some("low"));
        let large = eval_context(&ctx, "large");
        assert_ne!(large.cfg["weak"]["effort"].as_str(), Some("low"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_triangle_setup_puts_the_weak_model_on_the_worker_slots_and_keeps_given_ones() {
        let mut cfg = json!({"main": {"kind": "claude-cli", "model": "sonnet"}, "weak": {"kind": "claude-cli", "model": "haiku"},
                             "triangle": {"slots": {"nostos": {"kind": "openai", "model": "x"}}}});
        triangle_config(&mut cfg);
        assert_eq!(cfg["triangle"]["worker_mode"], "cloud_provider");
        assert_eq!(cfg["triangle"]["slots"]["orchestrator"]["model"], "sonnet");
        assert_eq!(cfg["triangle"]["slots"]["telemach"]["model"], "haiku");
        assert_eq!(cfg["triangle"]["slots"]["telemach"]["effort"], "low");
        assert_eq!(cfg["triangle"]["slots"]["nostos"]["model"], "x");
        assert!(SETUPS.contains(&"triangle"));
    }

    #[test]
    fn an_eval_runs_unattended_in_the_sandbox_without_changing_the_caller() {
        let (ctx, d) = ctx("unattended");
        let run = eval_context(&ctx, "large");
        assert_eq!((run.cfg["edit_policy"].as_str(), run.cfg["run_policy"].as_str(), run.cfg["sandbox"].as_str()),
                   (Some("all"), Some("all"), Some("bwrap")));
        assert_eq!(run.cfg["auto_learn"], json!(false));
        assert_eq!(run.cfg["auto_skills"], json!(false));
        assert_eq!(ctx.cfg["run_policy"].as_str(), Some("safe"), "the caller keeps its policy");
        assert_eq!(ctx.cfg["sandbox"].as_str(), Some("off"), "the caller keeps its sandbox");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_killed_eval_leaves_no_widened_rights_behind() {
        let (ctx, d) = ctx("killed");
        let (file, backup) = (ctx.root.join("config.json"), ctx.root.join(crate::config::EVAL_BACKUP));
        fs::write(&file, r#"{"run_policy": "safe"}"#).unwrap();
        std::mem::forget(widen_eval_config(&ctx).unwrap()); // no Drop, as after a kill
        assert_eq!(crate::config::load(&ctx.root).cfg["run_policy"], "all", "this process lives, so the eval still runs");
        assert!(widen_eval_config(&ctx).err().unwrap().contains("another eval"));
        let mut v: Value = serde_json::from_str(&fs::read_to_string(&backup).unwrap()).unwrap();
        v["pid"] = json!(0);
        fs::write(&backup, v.to_string()).unwrap();
        assert_eq!(crate::config::load(&ctx.root).cfg["run_policy"], "safe");
        assert_eq!(fs::read_to_string(&file).unwrap(), r#"{"run_policy": "safe"}"#);
        assert!(!backup.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_cluster_setup_runs_the_weak_model() {
        let (mut ctx, d) = ctx("cluster-weak");
        let repo = repo(&d);
        let file = tasks(&d, &repo, if cfg!(windows) { "if not exist README.md exit 1" } else { "test -f README.md" }, "Say what the project is.");
        let (address, seen) = crate::llm::fake::serve(vec![reply("the task is done", 30, 3), reply("PASS: done", 10, 1),
                                                          reply("PASS: done", 10, 1)]);
        endpoint(&mut ctx, &address, "main");
        endpoint(&mut ctx, &address, "weak");
        ctx.cfg["main"]["model"] = json!("main-model");
        ctx.cfg["weak"]["model"] = json!("weak-model");
        let parsed = parse_tasks(&file).unwrap();
        let result = run_setup(&ctx, file.to_str().unwrap(), "cluster", &parsed).unwrap();
        assert_eq!(result.model, "weak-model");
        assert_eq!(result.passed(), 1);
        let profile: Value = serde_json::from_str(&fs::read_to_string(ctx.root.join("clusters/profiles").join(format!("{}.json", CLUSTER_PROFILE))).unwrap()).unwrap();
        assert_eq!(profile["single_model"], true);
        let run: Value = serde_json::from_str(&fs::read_to_string(ctx.root.join("eval/runs").join(format!("{}.json", result.run_id))).unwrap()).unwrap();
        assert_eq!((run["setup"].as_str(), run["route"].as_str()), (Some("cluster"), Some("cluster")));
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty());
        assert!(seen.iter().all(|s| s.body["model"] == "weak-model"), "the cluster arm must not call the main model: {:?}",
                seen.iter().map(|s| s.body["model"].clone()).collect::<Vec<_>>());
        assert!(seen.iter().any(|s| s.body["messages"][0]["content"].as_str().unwrap_or("").contains("part of the Penelope cluster")),
                "the cluster arm must start the cluster");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_cascade_setup_keeps_the_validator_and_escalates_to_the_main_model() {
        let (mut ctx, d) = ctx("cluster-cascade");
        let repo = repo(&d);
        let file = tasks(&d, &repo, if cfg!(windows) { "if not exist README.md exit 1" } else { "test -f README.md" }, "Say what the project is.");
        // The small worker answers, the validator says FAIL, the main model redoes the part, the validator passes.
        let (address, seen) = crate::llm::fake::serve(vec![
            reply("a first try", 30, 3),
            reply("FAIL: coder named no file", 10, 1),
            reply("a second try with the file", 30, 3),
            tool_call("read", json!({"path": "README.md"}), 10, 1),
            reply("PASS: README.md was read", 10, 1),
        ]);
        endpoint(&mut ctx, &address, "main");
        endpoint(&mut ctx, &address, "weak");
        ctx.cfg["main"]["model"] = json!("main-model");
        ctx.cfg["weak"]["model"] = json!("weak-model");
        let parsed = parse_tasks(&file).unwrap();
        let result = run_setup(&ctx, file.to_str().unwrap(), "cluster-cascade", &parsed).unwrap();
        assert_eq!(result.model, "weak-model", "the table names the model that works first");
        assert_eq!(result.passed(), 1);
        let profile: Value = serde_json::from_str(&fs::read_to_string(ctx.root.join("clusters/profiles").join(format!("{}.json", CASCADE_PROFILE))).unwrap()).unwrap();
        assert_eq!(profile["single_model"], false, "single_model would skip the validator, and the cascade needs its verdict");
        assert_eq!(profile["escalate_model"], "main");
        assert_eq!(profile["name"], CASCADE_PROFILE);
        assert_eq!(profile["retries"], 0);
        let plain = eval_profile(false).1;
        assert_eq!(plain["single_model"], true, "the plain cluster setup stays as measured");
        assert!(plain.get("escalate_model").is_none());
        let models: Vec<String> = seen.lock().unwrap().iter().map(|s| s.body["model"].as_str().unwrap_or("").to_string()).collect();
        assert_eq!(models, vec!["weak-model", "weak-model", "main-model", "weak-model", "weak-model"], "{:?}", models);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_eval_reports_escalation_per_task_in_the_table_and_in_runs_md() {
        let (mut ctx, d) = ctx("cascade-report");
        let repo = repo(&d);
        let file = tasks(&d, &repo, if cfg!(windows) { "if not exist README.md exit 1" } else { "test -f README.md" }, "Say what the project is.");
        let (address, _seen) = crate::llm::fake::serve(vec![
            reply("a first try", 30, 3),
            reply("FAIL: coder named no file", 10, 1),
            reply("a second try with the file", 30, 3),
            tool_call("read", json!({"path": "README.md"}), 10, 1),
            reply("PASS: README.md was read", 10, 1),
        ]);
        endpoint(&mut ctx, &address, "main");
        endpoint(&mut ctx, &address, "weak");
        ctx.cfg["main"]["model"] = json!("main-model");
        ctx.cfg["weak"]["model"] = json!("weak-model");
        let parsed = parse_tasks(&file).unwrap();
        let result = run_setup(&ctx, file.to_str().unwrap(), "cluster-cascade", &parsed).unwrap();
        assert!(result.tasks[0].escalated, "the cluster file says it escalated");
        assert_eq!((result.escalated(), result.escalated_text()), (1, "1 of 1".to_string()));
        let text = table(std::slice::from_ref(&result));
        assert!(text.lines().next().unwrap().contains("escalated"), "{}", text);
        assert!(text.contains("1 of 1") && text.contains("· escalated yes"), "{}", text);
        let runs = d.join("RUNS.md");
        append_runs_doc(&runs, file.to_str().unwrap(), std::slice::from_ref(&result)).unwrap();
        let doc = fs::read_to_string(&runs).unwrap();
        assert!(doc.contains("| escalated |") && doc.contains("escalated 1 of 1 tasks"), "{}", doc);
        let run: Value = serde_json::from_str(&fs::read_to_string(ctx.root.join("eval/runs").join(format!("{}.json", result.run_id))).unwrap()).unwrap();
        assert_eq!(run["results"][0]["escalated"], true);
        let plain = SetupResult { setup: "cluster".into(), tasks: vec![TaskResult::default()], ..Default::default() };
        assert_eq!(plain.escalated_text(), "-");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_split_setup_lets_the_planner_split_and_names_the_cascade_profile() {
        assert!(SETUPS.contains(&"cluster-split") && !ALL_SETUPS.contains(&"cluster-split"));
        assert!(is_cluster_setup("cluster-split") && is_cascade_setup("cluster-split") && !is_cascade_setup("cluster"));
        let task = Task { id: "t".into(), prompt: "do it".into(), repo: PathBuf::from("."), cwd: String::new(), copy: true,
                          check: "true".into(), check_timeout_seconds: 5, max_steps: 1, base_commit: String::new(), hide_check: true };
        let text = task_text(&task, Path::new("/w"), "cluster-split");
        assert!(text.contains(CASCADE_PROFILE) && text.contains("independent clusters"), "{}", text);
        assert!(!task_text(&task, Path::new("/w"), "cluster-cascade").contains("independent clusters"));
    }

    #[test]
    fn all_keeps_its_three_setups_and_the_cascade_is_named_by_hand() {
        assert_eq!(ALL_SETUPS, &["large", "large-subagents", "cluster"]);
        assert!(SETUPS.contains(&"cluster-cascade") && !ALL_SETUPS.contains(&"cluster-cascade"));
        assert!(is_cluster_setup("cluster-cascade") && is_cluster_setup("cluster") && !is_cluster_setup("large"));
        let (ctx, d) = ctx("cascade-effort");
        let run = eval_context(&ctx, "cluster-cascade");
        assert_eq!(run.cfg["weak"]["effort"].as_str(), Some("low"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_check_root_comes_from_the_environment_first() {
        assert_eq!(penelope_root(Some("/opt/penelope".into())), Some(PathBuf::from("/opt/penelope")));
        let built = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
        assert_eq!(penelope_root(None), Some(built.clone()), "a test build still finds its own source folder");
        assert_eq!(penelope_root(Some("".into())), Some(built));
        let gone = std::env::temp_dir().join(format!("penelope-no-build-{}", std::process::id()));
        assert_eq!(penelope_root_from(None, &gone), None, "a release binary must not name its CI build folder");
    }

    #[test]
    fn replay_refuses_a_writing_tool_and_touches_no_file() {
        let (mut ctx, d) = ctx("replay");
        let (address, seen) = crate::llm::fake::serve(vec![
            tool_call("write", json!({"path": d.join("forbidden.txt").to_string_lossy(), "text": "nope"}), 50, 5),
            reply("I did not write; replay is read-only.", 60, 6),
        ]);
        endpoint(&mut ctx, &address, "main");
        ctx.cfg["prices"] = json!({"test-model": [1.0, 2.0]});
        let id = "large-test";
        let record = json!({"schema": 1, "id": id, "setup": "large", "started": "2026-11-25 10:00", "model": "test-model", "dry": false,
                            "prompts": [{"id": "one", "prompt": "Create forbidden.txt with the text nope.", "check": "test -f forbidden.txt"}],
                            "results": []});
        save_run(&ctx, id, &record).unwrap();
        let text = replay(&ctx, id, "test-model").unwrap();
        assert!(text.starts_with("REPLAY IS READ-ONLY") && text.contains("refused: write") && text.contains("110 in / 11 out"), "{}", text);
        assert!(!d.join("forbidden.txt").exists());
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].body["messages"][1]["content"], "Create forbidden.txt with the text nope.");
        let tool_result = seen[1].body["messages"].as_array().unwrap().iter().find(|m| m["role"] == "tool").unwrap();
        assert!(tool_result["content"].as_str().unwrap().contains("replay is read-only"), "{}", tool_result);
        assert!(replay(&ctx, "no-such-run", "test-model").unwrap_err().contains("no eval run"));
        let _ = fs::remove_dir_all(&d);
    }

    /// The text of every message a fake endpoint received, joined, to look for a word in what the model was shown.
    fn seen_text(seen: &std::sync::Mutex<Vec<crate::llm::fake::Seen>>) -> String {
        seen.lock().unwrap().iter().map(|s| s.body["messages"].to_string()).collect::<Vec<_>>().join("\n")
    }

    fn bare_task(check: &str) -> Task {
        Task { id: "x".into(), prompt: "Do it".into(), repo: PathBuf::from("."), cwd: String::new(), copy: false, check: check.into(),
               check_timeout_seconds: 5, max_steps: 1, base_commit: String::new(), hide_check: false }
    }

    #[test]
    fn a_hidden_check_names_no_command_and_the_default_still_shows_it() {
        let shown = bare_task("python3 secret_check.py");
        for setup in SETUPS {
            let text = task_text(&shown, Path::new("/work/x"), setup);
            assert!(text.contains("secret_check.py") && text.contains("The check command that judges the result"), "{}: {}", setup, text);
            assert!(!text.contains("hidden check"), "{}", text);
        }
        let hidden = Task { hide_check: true, ..shown };
        for setup in SETUPS {
            let text = task_text(&hidden, Path::new("/work/x"), setup);
            assert!(!text.contains("secret_check.py") && !text.contains("check command"), "{}: {}", setup, text);
            assert!(text.contains("A hidden check runs after you stop"), "{}", text);
        }
        // The field comes from the task line; a line without it keeps today's default.
        let d = dir("hide-field");
        let repo = repo(&d);
        let file = d.join("two.jsonl");
        let line = |id: &str, extra: Value| {
            let mut v = json!({"id": id, "prompt": "Read it.", "setup": {"repo": repo.to_string_lossy()}, "check": "true"});
            if !extra.is_null() { v["hide_check"] = extra; }
            v.to_string()
        };
        fs::write(&file, format!("{}\n{}\n{}\n", line("a", json!(true)), line("b", Value::Null), line("c", json!(false)))).unwrap();
        let parsed = parse_tasks(&file).unwrap();
        assert_eq!(parsed.iter().map(|t| t.hide_check).collect::<Vec<_>>(), vec![true, false, false]);
        assert!(check_hidden(&parsed[0]) && !check_hidden(&parsed[1]));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_hide_check_flag_hides_the_command_for_every_task_and_runs_md_says_so() {
        let (mut ctx, d) = ctx("hide-flag");
        let repo = repo(&d);
        let check = if cfg!(windows) { "findstr /c:\"hello\" answer.txt && rem marker-of-the-check" } else { "grep -qx hello answer.txt # marker-of-the-check" };
        let file = tasks(&d, &repo, check, "Create answer.txt with the single word hello.");
        let replies = || vec![tool_call("write", json!({"path": "answer.txt", "text": "hello\n"}), 10, 1), reply("created answer.txt", 10, 1)];
        let (address, seen) = crate::llm::fake::serve(replies());
        endpoint(&mut ctx, &address, "main");
        let runs = d.join("RUNS.md");
        let text = eval_with(&ctx, file.to_str().unwrap(), "large", Some(&runs), Options { hide_check: true }).unwrap();
        assert!(text.contains("one: pass"), "{}", text);
        let shown = seen_text(&seen);
        assert!(!shown.contains("marker-of-the-check") && shown.contains("A hidden check runs after you stop"), "{}", shown);
        let doc = fs::read_to_string(&runs).unwrap();
        assert!(doc.contains("shown in 0 of 1 tasks, hidden in 1"), "{}", doc);
        let run = load_run(&ctx, text.lines().find(|l| l.contains("large-")).unwrap().split_whitespace().last().unwrap()).unwrap();
        assert_eq!(run["prompts"][0]["check_hidden"], true);
        // Without the flag the same task file shows the command, as before.
        let (address, seen) = crate::llm::fake::serve(replies());
        endpoint(&mut ctx, &address, "main");
        let text = eval(&ctx, file.to_str().unwrap(), "large", Some(&runs)).unwrap();
        assert!(text.contains("one: pass"), "{}", text);
        assert!(seen_text(&seen).contains("marker-of-the-check"));
        let doc = fs::read_to_string(&runs).unwrap();
        assert!(doc.contains("shown in 1 of 1 tasks, hidden in 0") && doc.contains("leaks the check"), "{}", doc);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_no_cluster_sentence_stays_in_every_setup_except_the_two_that_may_delegate() {
        let task = bare_task("true");
        let sentence = "Do not start a cluster or a subagent of your own";
        for setup in SETUPS {
            let text = task_text(&task, Path::new("/work/x"), setup);
            let delegating = *setup == "agent-subagents" || *setup == "orchestrator";
            assert_eq!(text.contains(sentence), !delegating, "{}: {}", setup, text);
            assert!(may_delegate(setup) == delegating);
        }
        assert!(task_text(&task, Path::new("/work/x"), "orchestrator").contains("eval-checked"));
        assert!(!task_text(&task, Path::new("/work/x"), "agent-subagents").contains("cluster"));
        // The sentence of the old setups is byte for byte what it was.
        let old = task_text(&task, Path::new("/work/x"), "large");
        assert!(old.ends_with("The check command that judges the result is `true`. Do not start a cluster or a subagent of your own; do the task here and then stop.\n\nTask: Do it"), "{}", old);
    }

    #[test]
    fn the_two_new_setups_are_known_and_all_keeps_its_members() {
        assert!(SETUPS.contains(&"agent-subagents") && SETUPS.contains(&"orchestrator"));
        assert_eq!(ALL_SETUPS, &["large", "large-subagents", "cluster"]);
        assert!(!ALL_SETUPS.contains(&"agent-subagents") && !ALL_SETUPS.contains(&"orchestrator"));
        assert!(!is_cluster_setup("orchestrator") && !is_cluster_setup("agent-subagents"));
        assert_eq!(setup_model(&json_ctx(), "orchestrator"), "weak-model");
        assert_eq!(setup_model(&json_ctx(), "agent-subagents"), "main-model");
        let (ctx, d) = ctx("unknown-setup");
        let repo = repo(&d);
        let file = tasks(&d, &repo, "true", "Read it.");
        let err = eval(&ctx, file.to_str().unwrap(), "nonsense", None).unwrap_err();
        assert!(err.contains("agent-subagents") && err.contains("orchestrator"), "{}", err);
        let _ = fs::remove_dir_all(&d);
    }

    fn json_ctx() -> Ctx {
        Ctx { root: PathBuf::from("."), cfg: json!({"main": {"model": "main-model"}, "weak": {"model": "weak-model"}}) }
    }

    #[test]
    fn the_two_new_setups_open_the_subagent_and_cluster_tools() {
        let (mut ctx, d) = ctx("delegating-context");
        ctx.cfg["main"] = json!({"kind": "openai", "base_url": "http://127.0.0.1:1/v1", "model": "main-model"});
        ctx.cfg["weak"] = json!({"kind": "openai", "base_url": "http://127.0.0.1:1/v1", "model": "weak-model"});
        ctx.cfg["permissions"] = json!({"subagents": "ask", "create": "deny"});
        let agents = eval_context(&ctx, "agent-subagents");
        assert_eq!(agents.cfg["delegate"], "offer");
        assert_eq!((agents.cfg["permissions"]["subagents"].as_str(), agents.cfg["permissions"]["create"].as_str()), (Some("allow"), Some("allow")));
        assert_eq!(agents.cfg["main"]["model"], "main-model");
        let tools = crate::mcp::main_tools(&agents);
        assert!(tools.contains(&"agent") && tools.contains(&"scout") && tools.contains(&"scouts"), "{:?}", tools);
        let orch = eval_context(&ctx, "orchestrator");
        assert_eq!(orch.cfg["delegate"], "off");
        assert_eq!(orch.cfg["main"]["model"], "weak-model", "the session model is the weak model");
        assert_eq!(orch.cfg["weak"]["effort"].as_str(), Some("low"));
        assert_eq!(orch.cfg["permissions"]["subagents"].as_str(), Some("allow"));
        let tools = crate::mcp::main_tools(&orch);
        for name in ["cluster_start", "cluster_status", "cluster_kill", "cluster_profile", "cluster_spawn", "cluster_respawn"] {
            assert!(tools.contains(&name), "{} is missing: {:?}", name, tools);
        }
        // Every other setup keeps the person's permissions and its own model.
        let large = eval_context(&ctx, "large");
        assert_eq!((large.cfg["delegate"].as_str(), large.cfg["permissions"]["subagents"].as_str(), large.cfg["main"]["model"].as_str()),
                   (Some("off"), Some("ask"), Some("main-model")));
        assert_eq!(ctx.cfg["permissions"]["subagents"], "ask", "the caller keeps its settings");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn table_and_runs_md_have_subagent_and_cluster_columns_and_a_dash_elsewhere() {
        let task = |id: &str, subagents: Option<u64>, clusters: Option<u64>, parts: Option<u64>| TaskResult {
            id: id.into(), passed: true, tokens_in: 10, tokens_out: 2, eur: 0.01, wall_ms: 1000, subagents, clusters, parts, ..Default::default() };
        let agents = SetupResult { setup: "agent-subagents".into(), run_id: "agent-subagents-1".into(), model: "m".into(),
                                   tasks: vec![task("a", Some(2), None, None), task("b", Some(0), None, None)], check_shown: 2 };
        let orch = SetupResult { setup: "orchestrator".into(), run_id: "orchestrator-1".into(), model: "w".into(),
                                 tasks: vec![task("a", None, Some(3), Some(5)), task("b", None, Some(1), Some(2))], check_shown: 0 };
        let large = SetupResult { setup: "large".into(), run_id: "large-1".into(), model: "m".into(), tasks: vec![task("a", None, None, None)], check_shown: 1 };
        assert_eq!((agents.subagents_text(), agents.clusters_text()), ("2".to_string(), "-".to_string()));
        assert_eq!((orch.subagents_text(), orch.clusters_text()), ("-".to_string(), "4 (7 parts)".to_string()));
        assert_eq!((large.subagents_text(), large.clusters_text()), ("-".to_string(), "-".to_string()));
        let all = [large.clone(), agents.clone(), orch.clone()];
        let text = table(&all);
        let header = text.lines().next().unwrap();
        assert!(header.contains("subagents") && header.contains("clusters"), "{}", header);
        let row = |name: &str| text.lines().find(|l| l.starts_with(name)).unwrap().to_string();
        let cells = |name: &str| row(name).split_whitespace().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(cells("large ")[9..], ["-", "-"], "{}", text);
        assert_eq!(cells("agent-subagents")[9..], ["2", "-"], "{}", text);
        assert_eq!(cells("orchestrator")[9..], ["-", "4", "(7", "parts)"], "{}", text);
        assert!(text.contains("a: pass") && text.contains("· subagents 2 · clusters - · parts -") && text.contains("· subagents - · clusters 3 · parts 5"), "{}", text);
        let d = dir("columns");
        let runs = d.join("RUNS.md");
        append_runs_doc(&runs, "tasks.jsonl", &all).unwrap();
        let doc = fs::read_to_string(&runs).unwrap();
        assert!(doc.contains("| escalated | subagents | clusters | run id |"), "{}", doc);
        assert!(doc.contains("| agent-subagents | 2 | 2 | 20 | 0 | 4 | 0.0200 | 2.0s | - | 2 | - | `agent-subagents-1` |"), "{}", doc);
        assert!(doc.contains("| orchestrator | 2 | 2 | 20 | 0 | 4 | 0.0200 | 2.0s | - | - | 4 (7 parts) | `orchestrator-1` |"), "{}", doc);
        assert!(doc.contains("| large | 1 | 1 | 10 | 0 | 2 | 0.0100 | 1.0s | - | - | - | `large-1` |"), "{}", doc);
        assert!(doc.contains("(orchestrator): shown in 0 of 2 tasks, hidden in 2"), "{}", doc);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn subagents_are_counted_from_the_agent_run_files_and_the_scout_stats() {
        let (ctx, d) = ctx("count-subagents");
        fs::create_dir_all(ctx.root.join("agents/runs")).unwrap();
        fs::write(ctx.root.join("agents/runs/100.json"), "{}").unwrap();
        fs::write(ctx.root.join("stats.json"), r#"{"scout": {"tasks": 4}}"#).unwrap();
        let before = delegation_snapshot(&ctx);
        assert_eq!(delegation_counts(&ctx, &before), (0, 0, 0));
        fs::write(ctx.root.join("agents/runs/200.json"), "{}").unwrap();
        fs::write(ctx.root.join("agents/runs/200-1.json"), "{}").unwrap();
        fs::write(ctx.root.join("stats.json"), r#"{"scout": {"tasks": 7}}"#).unwrap();
        assert_eq!(delegation_counts(&ctx, &before), (5, 0, 0), "two agent runs and three scout tasks");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_agent_subagents_setup_lets_the_main_model_call_agent_and_counts_the_run() {
        let (mut ctx, d) = ctx("agent-subagents");
        let repo = repo(&d);
        let file = tasks(&d, &repo, if cfg!(windows) { "if not exist README.md exit 1" } else { "test -f README.md" }, "Say what the project is.");
        let (address, seen) = crate::llm::fake::serve(vec![
            tool_call("agent", json!({"name": "helper", "goal": "Read README.md and report what it says.", "verify": false, "max_steps": 3, "wait": true}), 100, 10),
            reply("no plan in JSON", 10, 1),             // the router, which is the main model in this setup; its answer is no plan, so the fixed plan runs
            reply("plan: read the README", 10, 1),
            reply("worker read the README", 20, 2),
            reply("report: the README names the task repo", 30, 3),
            reply("the project is the task repo", 40, 4),
        ]);
        endpoint(&mut ctx, &address, "main");
        endpoint(&mut ctx, &address, "weak");
        ctx.cfg["main"]["model"] = json!("main-model");
        ctx.cfg["weak"]["model"] = json!("weak-model");
        ctx.cfg["prices"] = json!({"main-model": [1.0, 2.0], "weak-model": [0.5, 1.0]});
        let parsed = parse_tasks(&file).unwrap();
        let result = run_setup(&ctx, file.to_str().unwrap(), "agent-subagents", &parsed).unwrap();
        let t = &result.tasks[0];
        assert_eq!((t.passed, t.subagents, t.clusters, t.parts), (true, Some(1), Some(0), Some(0)), "{:?}", t);
        // Every call is in the usage delta, the subagent steps included; without a router call: 100 + 10 + 10 + 20 + 30 in,
        // 10 + 1 + 1 + 2 + 3 out.
        assert_eq!((t.tokens_in, t.tokens_out), (170, 17), "{:?}", t);
        assert!(t.eur > 0.0);
        assert_eq!(result.model, "main-model");
        let shown = seen_text(&seen);
        assert!(!shown.contains("Do not start a cluster or a subagent"), "{}", shown);
        let run: Value = serde_json::from_str(&fs::read_to_string(ctx.root.join("eval/runs").join(format!("{}.json", result.run_id))).unwrap()).unwrap();
        assert_eq!((run["results"][0]["subagents"].as_u64(), run["results"][0]["clusters"].as_u64()), (Some(1), Some(0)));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_orchestrator_setup_lets_the_weak_model_start_a_cluster_and_counts_it() {
        let (mut ctx, d) = ctx("orchestrator");
        let repo = repo(&d);
        let file = tasks(&d, &repo, if cfg!(windows) { "if not exist README.md exit 1" } else { "test -f README.md" }, "Say what the project is.");
        let (address, seen) = crate::llm::fake::serve(vec![
            tool_call("cluster_start", json!({"goal": "Read README.md and say what the project is.", "profile": "eval-checked"}), 100, 10),
            reply("the coder read the README", 20, 2),
            reply("PASS: the README was read", 30, 3),
            reply("the cluster finished", 40, 4),
        ]);
        endpoint(&mut ctx, &address, "main");
        endpoint(&mut ctx, &address, "weak");
        ctx.cfg["main"]["model"] = json!("main-model");
        ctx.cfg["weak"]["model"] = json!("weak-model");
        let parsed = parse_tasks(&file).unwrap();
        let result = run_setup(&ctx, file.to_str().unwrap(), "orchestrator", &parsed).unwrap();
        let t = &result.tasks[0];
        assert_eq!((t.passed, t.subagents, t.clusters, t.parts), (true, Some(0), Some(1), Some(2)), "{:?} {:?}", t, seen_text(&seen));
        assert_eq!((t.tokens_in, t.tokens_out), (190, 19), "the cluster parts are inside the usage delta: {:?}", t);
        assert_eq!(result.model, "weak-model");
        assert_eq!(result.clusters_text(), "1 (2 parts)");
        let models: Vec<String> = seen.lock().unwrap().iter().map(|s| s.body["model"].as_str().unwrap_or("").to_string()).collect();
        assert!(models.iter().all(|m| m == "weak-model"), "the whole arm stays on the weak model: {:?}", models);
        let shown = seen_text(&seen);
        assert!(!shown.contains("Do not start a cluster or a subagent") && shown.contains("eval-worker"), "{}", shown);
        for name in ORCHESTRATOR_PROFILES {
            let p: Value = serde_json::from_str(&fs::read_to_string(ctx.root.join("clusters/profiles").join(format!("{}.json", name))).unwrap()).unwrap();
            assert_eq!(p["worktree"], false);
            assert_eq!(p["validator"].is_object(), *name == "eval-checked");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_thread_and_a_profile_inside_an_eval_task_use_the_task_folder() {
        let (ctx, d) = ctx("task-thread");
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        let inside = with_eval_task(&work, || {
            let seen = spawn_in_task(|| (task_cwd(), in_eval_task())).join().unwrap();
            (seen, crate::clusters::profile(&ctx, "coding").unwrap().worktree)
        });
        assert_eq!((inside.0 .0.as_str(), inside.0 .1, inside.1), (work.to_str().unwrap(), true, false), "a parallel cluster keeps the folder and the flag, and writes no worktree");
        assert!(crate::clusters::profile(&ctx, "coding").unwrap().worktree, "outside an eval the coding profile still uses a worktree");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_workflow_or_acp_task_folder_keeps_the_cluster_worktree_and_a_saved_profile_never_gets_the_eval_override() {
        let (ctx, d) = ctx("worktree-flag");
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        // acp.rs and workflows.rs set the task folder with `with_task_cwd`; that is no eval.
        let normal = with_task_cwd(&work, || (in_eval_task(), crate::clusters::profile(&ctx, "coding").unwrap().worktree));
        assert_eq!(normal, (false, true), "a normal run keeps the worktree");
        let (eval_view, saved_view) = with_eval_task(&work, || (crate::clusters::profile(&ctx, "coding").unwrap().worktree,
                                                              crate::clusters::profile_as_stored(&ctx, "coding").unwrap().worktree));
        assert_eq!((eval_view, saved_view), (false, true), "factories and create read the profile as stored");
        assert!(!in_eval_task());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_subagent_arm_runs_its_subagents_and_its_scout_on_the_main_model() {
        let (mut ctx, d) = ctx("pin-roles");
        ctx.cfg["main"] = json!({"kind": "openai", "base_url": "http://127.0.0.1:1/v1", "model": "main-model"});
        ctx.cfg["weak"] = json!({"kind": "openai", "base_url": "http://127.0.0.1:1/v1", "model": "weak-model"});
        let run = eval_context(&ctx, "agent-subagents");
        for role in ["worker", "judge"] {
            assert_eq!(crate::route::model_for(&run, role).unwrap()["model"], "main-model", "{}", role);
        }
        assert!(run.cfg["roles"]["router"].is_null());
        assert_eq!(crate::scout::model(&run)["model"], "main-model");
        // The Haiku arm and the plain arm keep the weak role models.
        for setup in ["orchestrator", "large"] {
            let other = eval_context(&ctx, setup);
            assert_eq!(crate::route::model_for(&other, "worker").unwrap()["model"], "weak-model", "{}", setup);
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_hidden_check_is_left_out_of_the_run_record_and_the_record_path_is_closed_to_the_model() {
        let (mut ctx, d) = ctx("record-hidden");
        let repo = repo(&d);
        let check = if cfg!(windows) { "findstr /c:\"hello\" answer.txt && rem marker-of-the-check" } else { "grep -qx hello answer.txt # marker-of-the-check" };
        let file = tasks(&d, &repo, check, "Create answer.txt with the single word hello.");
        let (address, _seen) = crate::llm::fake::serve(vec![tool_call("write", json!({"path": "answer.txt", "text": "hello\n"}), 10, 1), reply("done", 10, 1)]);
        endpoint(&mut ctx, &address, "main");
        let mut parsed = parse_tasks(&file).unwrap();
        parsed[0].hide_check = true;
        let result = run_setup(&ctx, file.to_str().unwrap(), "large", &parsed).unwrap();
        let path = ctx.root.join("eval/runs").join(format!("{}.json", result.run_id));
        let record = fs::read_to_string(&path).unwrap();
        assert!(!record.contains("marker-of-the-check") && !record.contains("check_output\": \"grep"), "{}", record);
        let v: Value = serde_json::from_str(&record).unwrap();
        assert!(v["prompts"][0].get("check").is_none() && v["tasks_path"] == "" && v["results"][0]["check_output"] == "", "{}", record);
        // A record of a task whose check is shown keeps the check, as before.
        parsed[0].hide_check = false;
        let shown = run_setup(&ctx, file.to_str().unwrap(), "large", &parsed).unwrap();
        let shown = fs::read_to_string(ctx.root.join("eval/runs").join(format!("{}.json", shown.run_id))).unwrap();
        assert!(shown.contains("marker-of-the-check"));
        // During an eval task a file tool is refused for the records, and still works in the task folder.
        let work = d.join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("a.txt"), "ok").unwrap();
        let (refused, allowed, outside) = with_eval_task(&work, || (
            crate::mcp::call_raw(&ctx, "read", &json!({"path": path.to_string_lossy()})).unwrap(),
            crate::mcp::call_raw(&ctx, "read", &json!({"path": "a.txt"})).unwrap(),
            crate::mcp::call_raw(&ctx, "grep", &json!({"text": "marker", "dir": ctx.root.join("eval/runs").to_string_lossy()})).unwrap()));
        assert!(refused.contains("NOT called") && !refused.contains("marker"), "{}", refused);
        assert!(allowed.contains("ok"), "{}", allowed);
        assert!(outside.contains("NOT called") && !outside.contains("marker-of-the-check"), "{}", outside);
        // Outside an eval the same read works.
        assert!(crate::mcp::call_raw(&ctx, "read", &json!({"path": path.to_string_lossy()})).unwrap().contains("prompts"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_on_disk_config_carries_the_delegation_keys_per_setup_and_is_restored() {
        let (mut ctx, d) = ctx("disk-config");
        ctx.cfg["main"] = json!({"kind": "openai", "model": "main-model"});
        ctx.cfg["weak"] = json!({"kind": "openai", "model": "weak-model"});
        let path = ctx.root.join("config.json");
        let original = r#"{"permissions":{"subagents":"ask"},"delegate":"auto"}"#;
        fs::write(&path, original).unwrap();
        let read = || serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap()).unwrap();
        {
            let guard = widen_eval_config(&ctx).unwrap();
            guard.apply_setup("orchestrator").unwrap();
            let on_disk = read();
            assert_eq!((on_disk["permissions"]["subagents"].as_str(), on_disk["permissions"]["create"].as_str(), on_disk["main"]["model"].as_str()),
                       (Some("allow"), Some("allow"), Some("weak-model")), "{}", on_disk);
            guard.apply_setup("agent-subagents").unwrap();
            let on_disk = read();
            assert_eq!((on_disk["delegate"].as_str(), on_disk["roles"]["worker"]["model"].as_str(), on_disk["scout"]["model"].as_str(), on_disk["main"]["model"].as_str()),
                       (Some("offer"), Some("main-model"), Some("main-model"), None), "main is not swapped for the Sonnet arm: {}", on_disk);
            guard.apply_setup("large").unwrap();
            let on_disk = read();
            assert_eq!((on_disk["permissions"]["subagents"].as_str(), on_disk["delegate"].as_str()), (Some("ask"), Some("auto")), "another setup starts from the base: {}", on_disk);
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn both_delegating_setups_count_both_kinds_and_a_failed_scout_counts() {
        let (mut ctx, d) = ctx("both-counts");
        let repo = repo(&d);
        let file = tasks(&d, &repo, if cfg!(windows) { "if not exist README.md exit 1" } else { "test -f README.md" }, "Say what the project is.");
        // The Sonnet arm starts a cluster; the built-in solo profile has a worker and a validator.
        let (address, _seen) = crate::llm::fake::serve(vec![
            tool_call("cluster_start", json!({"goal": "Read README.md.", "profile": "solo"}), 10, 1),
            reply("the coder read it", 10, 1),
            reply("PASS: read", 10, 1),
            reply("done", 10, 1),
        ]);
        endpoint(&mut ctx, &address, "main");
        endpoint(&mut ctx, &address, "weak");
        let parsed = parse_tasks(&file).unwrap();
        let result = run_setup(&ctx, file.to_str().unwrap(), "agent-subagents", &parsed).unwrap();
        let t = &result.tasks[0];
        assert_eq!((t.subagents, t.clusters, t.parts), (Some(0), Some(1), Some(2)), "{:?}", t);
        assert_eq!((result.subagents_text(), result.clusters_text()), ("0".to_string(), "1 (2 parts)".to_string()));
        // A scout that failed still counts as started.
        fs::write(ctx.root.join("stats.json"), r#"{"scout": {"tasks": 2, "failed": 1}}"#).unwrap();
        assert_eq!(scout_tasks(&ctx), 3);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_chat_setups_stop_after_the_max_steps_of_the_task() {
        let (mut ctx, d) = ctx("max-steps");
        let repo = repo(&d);
        let file = tasks(&d, &repo, "true", "Read the project.");
        let calls = || (0..6).map(|_| tool_call("read", json!({"path": "README.md"}), 10, 1)).collect::<Vec<_>>();
        let mut parsed = parse_tasks(&file).unwrap();
        assert_eq!(parsed[0].max_steps, 12, "the default of the task file stays 12");
        for (setup, steps) in [("large", 2usize), ("agent-subagents", 3), ("orchestrator", 4)] {
            let (address, seen) = crate::llm::fake::serve(calls());
            endpoint(&mut ctx, &address, "main");
            endpoint(&mut ctx, &address, "weak");
            parsed[0].max_steps = steps;
            let _ = run_setup(&ctx, file.to_str().unwrap(), setup, &parsed).unwrap();
            assert_eq!(seen.lock().unwrap().len(), steps, "{} must make {} model calls", setup, steps);
        }
        let _ = fs::remove_dir_all(&d);
    }
}
