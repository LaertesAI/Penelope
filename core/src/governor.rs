//! The governor: how many subagents and background jobs this PC carries at the same time, and the queue for the rest.
//!
//! Every Penelope process of the user shares one table, `~/.penelope/state/governor/slots.json`, under a file lock. A
//! subagent or a job takes a slot before it starts and gives it back when it ends. Six sessions that all start
//! subagents therefore share the slots of one machine; what finds no slot waits in the queue and starts when one is
//! free. The slot of a process that died is taken back on the next look, so a crash blocks nothing.
//!
//! The order of the queue: the session with the fewest running parts goes first, then the longest wait. A session that
//! asks for twenty subagents cannot hold back a session that asks for one.
//!
//! The limits come from the hardware (cores, memory, a short speed test of one core) and are a hard cap. The config
//! keys `limits.agents`, `limits.builds` and `limits.jobs` can lower them and never raise them. While memory is short,
//! no second part of a kind starts. There is no limit on how long a part may run. A build job that writes nothing for
//! `build_idle_secs` (600, 0 = never) gives its place back and runs on; `run` waits at most `build_wait_secs` for a place.
//!
//! A subagent inside a subagent never waits: its parent holds a slot until the child is done, so waiting could block
//! both for ever. It takes a free slot if there is one and runs without one otherwise.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

/// What a slot is for. A build (cargo, gradle, docker build, a test suite) loads the whole PC, a server or a watcher
/// does not. They count apart, so a dev server that runs all day never blocks a build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Agent,
    Build,
    Job,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self { Kind::Agent => "agent", Kind::Build => "build", Kind::Job => "job" }
    }
    /// Memory in GB that has to be free before one more of this kind starts while others run.
    fn needs_gb(self) -> f64 {
        match self { Kind::Agent => 0.8, Kind::Build => 2.5, Kind::Job => 0.3 }
    }
}

/// The hardware the limits follow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Machine {
    pub cores: usize,
    pub ram_gb: f64,
    /// Speed of one core against a desktop core of 2022, which is 1.0.
    pub speed: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub agents: usize,
    pub builds: usize,
    pub jobs: usize,
}

impl Limits {
    fn of(&self, kind: Kind) -> usize {
        match kind { Kind::Agent => self.agents, Kind::Build => self.builds, Kind::Job => self.jobs }
    }
}

/// No PC gets more than this, however large it is.
const HARD: Limits = Limits { agents: 12, builds: 4, jobs: 24 };
/// Memory that stays free for the person's own programs.
const FLOOR_GB: f64 = 1.0;
const POLL: Duration = Duration::from_millis(400);

/// The limits of a machine. Memory: a quarter, at least 3 GB, stays with the person; a subagent counts 1 GB, a build
/// 4 GB. Cores: a subagent counts 1.5 cores of speed 1.0, a build 5. Every PC gets at least one of each.
pub fn limits_for(m: &Machine) -> Limits {
    let ram = (m.ram_gb - (m.ram_gb * 0.25).max(3.0)).max(0.0);
    let cpu = m.cores as f64 * m.speed.clamp(0.4, 1.6);
    let fit = |by_ram: f64, by_cpu: f64, hard: usize| (by_ram.min(by_cpu).floor() as usize).clamp(1, hard);
    Limits { agents: fit(ram, cpu / 1.5, HARD.agents), builds: fit(ram / 4.0, cpu / 5.0, HARD.builds), jobs: fit(ram / 0.5, cpu * 1.5, HARD.jobs).max(2) }
}

/// One core, 40 million steps of an integer mix: about 40 ms on a desktop core of 2022. A debug build is not measured.
fn measure_speed() -> f64 {
    if cfg!(debug_assertions) {
        return 1.0;
    }
    let started = std::time::Instant::now();
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for i in 0..40_000_000u64 {
        x = (x ^ i).wrapping_mul(0xff51_afd7_ed55_8ccd).rotate_left(23);
    }
    std::hint::black_box(x);
    0.040 / started.elapsed().as_secs_f64().max(0.001)
}

/// The machine, measured once. The speed is stored in `machine.json` and measured again
/// after 30 days: a first start on battery or during a build gives a low number.
pub fn machine() -> Machine {
    static M: OnceLock<Machine> = OnceLock::new();
    *M.get_or_init(|| {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        let ram_gb = crate::agents::memory_gb().0;
        let file = home().join("machine.json");
        let stored = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(|v| v["cores"].as_u64() == Some(cores as u64) && now().saturating_sub(v["at"].as_u64().unwrap_or(0)) < 30 * 86_400).and_then(|v| v["speed"].as_f64());
        let speed = stored.unwrap_or_else(|| {
            // The best of three: another program on the core makes a run slower, never faster.
            let s = (0..3).map(|_| measure_speed()).fold(0.0, f64::max);
            if !cfg!(debug_assertions) && std::fs::create_dir_all(home()).is_ok() {
                let _ = crate::fslock::write_atomic(&file, json!({"cores": cores, "speed": s, "at": now()}).to_string().as_bytes());
            }
            s
        });
        // A system that does not tell its memory counts as 8 GB.
        Machine { cores, ram_gb: if ram_gb > 0.5 { ram_gb } else { 8.0 }, speed }
    })
}

/// The limits of this PC with the lower wishes of the config.
pub fn limits(cfg: &Value) -> Limits {
    let hard = limits_for(&machine());
    let low = |key: &str, h: usize| match cfg["limits"][key].as_u64() { Some(n) if n > 0 => (n as usize).min(h), _ => h };
    Limits { agents: low("agents", hard.agents), builds: low("builds", hard.builds), jobs: low("jobs", hard.jobs) }
}

/// Build for a command that compiles, packs or tests, Job for everything else.
pub fn kind_of(command: &str) -> Kind {
    // A watcher or a dev server runs all day: it is a job, also when it compiles.
    static LONG: OnceLock<regex::Regex> = OnceLock::new();
    if LONG.get_or_init(|| regex::Regex::new(r"(?i)\s--(watch|watch-all|watchAll|continuous|looponfail)\b|:watch\b|\bpytest\b.*\s-f\b|\s(serve|dev|watch)\s*$|\b(cargo|tauri|run)\s+(watch|dev|serve)\b").unwrap()).is_match(command) {
        return Kind::Job;
    }
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(concat!(
        r"(?i)(^|[\s;&|(/\\])(",
        r"cargo(\.exe)?\s+(\+\S+\s+)?(b|build|t|test|c|check|clippy|install|bench|package|publish|doc|nextest|tauri\s+build|bundle|deb|xwin|zigbuild|ndk)\b",
        r"|(rustc|ninja|msbuild|xcodebuild|makepkg|rpmbuild|dpkg-buildpackage|makensis|pyinstaller|flatpak-builder|electron-builder)\b",
        r"|make(\s|$)|cmake\s+--build|gradlew?(\.bat)?\s|mvnw?\s|bazel\s+(build|test)|go\s+(build|test|install)\b",
        r"|(docker|podman)(\s+buildx|\s+compose|-compose)?\s+(--\S+\s+)*build\b|dotnet\s+(build|test|publish)|flutter\s+(build|test)|swift\s+(build|test)",
        r"|(npm|pnpm|yarn|bun)\s+(ci|install|i|test|build|run\s+(\S*:)?(build|test|tauri|package|dist)\S*)\b",
        r"|node\s+--test\b",
        r"|(npx|pnpm|yarn|bunx)\s+tauri\s+build|(pip|uv)\s+(install|wheel|build|sync)|pytest\b)")).unwrap());
    if re.is_match(command) { Kind::Build } else { Kind::Job }
}

// ---------------------------------------------------------------------------------------------------------- the table

#[cfg(test)]
thread_local! { static TEST_HOME: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) }; }

/// A test gives its table to a thread it starts: the folder is per thread.
#[cfg(test)]
pub(crate) fn test_home() -> Option<PathBuf> {
    TEST_HOME.with(|t| t.borrow().clone())
}

#[cfg(test)]
pub(crate) fn set_test_home(p: Option<PathBuf>) {
    TEST_HOME.with(|t| *t.borrow_mut() = p);
}

fn home() -> PathBuf {
    #[cfg(test)]
    if let Some(p) = TEST_HOME.with(|t| t.borrow().clone()) {
        return p;
    }
    crate::platform::penelope_home().join("state").join("governor")
}

/// The tests of other modules start many subagents at once; they do not share a queue.
fn off() -> bool {
    #[cfg(test)]
    return TEST_HOME.with(|t| t.borrow().is_none());
    #[cfg(not(test))]
    false
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn lives(entry: &Value) -> bool {
    entry["pid"].as_u64().map(|p| crate::ask::same_process(p as u32, entry["start"].as_u64())).unwrap_or(false)
}

/// A build job whose output file (`log`) did not change for `idle` seconds no longer holds its place: a hung test would
/// block every build of the PC. The job keeps running; when it writes again it counts again, unless the table was
/// rewritten in between.
fn silent(entry: &Value) -> bool {
    let (Some(log), Some(idle)) = (entry["log"].as_str(), entry["idle"].as_u64().filter(|i| *i > 0)) else { return false };
    let written = std::fs::metadata(log).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    now().saturating_sub(written.max(entry["since"].as_u64().unwrap_or(0))) >= idle
}

fn load(dir: &Path) -> (Vec<Value>, Vec<Value>) {
    let v: Value = std::fs::read_to_string(dir.join("slots.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let part = |k: &str| v[k].as_array().cloned().unwrap_or_default().into_iter().filter(|e| lives(e) && !silent(e)).collect();
    (part("running"), part("waiting"))
}

/// Changes the table under the lock. None when the folder cannot be written; the caller then runs without a limit,
/// because a broken state folder must not stop the work.
fn with_table<T>(dir: &Path, f: impl FnOnce(&mut Vec<Value>, &mut Vec<Value>) -> T) -> Option<T> {
    std::fs::create_dir_all(dir).ok()?;
    let _lock = crate::fslock::Lock::take(dir, "slots.lock").ok()?;
    let (mut running, mut waiting) = load(dir);
    let before = (running.clone(), waiting.clone());
    let out = f(&mut running, &mut waiting);
    if before != (running.clone(), waiting.clone()) || !dir.join("slots.json").exists() {
        crate::fslock::write_atomic(&dir.join("slots.json"), json!({"running": running, "waiting": waiting}).to_string().as_bytes()).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir.join("slots.json"), std::fs::Permissions::from_mode(0o600));
        }
    }
    Some(out)
}

fn count(list: &[Value], kind: Kind) -> usize {
    list.iter().filter(|e| e["kind"].as_str() == Some(kind.name())).count()
}

/// The ticket of `kind` that starts next: the session with the fewest running parts, then the oldest ticket.
fn next_ticket(running: &[Value], waiting: &[Value], kind: Kind) -> Option<String> {
    let busy = |session: &Value| running.iter().filter(|r| r["kind"].as_str() == Some(kind.name()) && r["session"] == *session).count();
    waiting.iter().enumerate().filter(|(_, w)| w["kind"].as_str() == Some(kind.name()))
        .min_by_key(|(i, w)| (busy(&w["session"]), *i)).and_then(|(_, w)| w["id"].as_str().map(str::to_string))
}

/// May one more part of `kind` start? `free_gb` is the memory that is free now. The first of a kind always may: a dev
/// server that runs all day on a full PC must not keep every subagent waiting.
fn room(running: &[Value], kind: Kind, limits: &Limits, free_gb: f64) -> bool {
    let same = count(running, kind);
    same < limits.of(kind) && (same == 0 || free_gb <= 0.0 || free_gb >= kind.needs_gb() + FLOOR_GB)
}

// ---------------------------------------------------------------------------------------------------------- the slots

/// The variable that tells a child process that it runs inside a slot.
pub const SLOT_ENV: &str = "PENELOPE_SLOT";

thread_local! { static INSIDE: Cell<bool> = const { Cell::new(false) }; }

/// True on a thread, or in a process, that works for a part that holds a slot.
pub fn inside() -> bool {
    INSIDE.with(|i| i.get()) || std::env::var_os(SLOT_ENV).is_some()
}

/// Marks this thread as part of a slot until the guard drops. A thread started by a part calls it with the value of
/// `inside()` of the thread that started it.
pub fn adopt(inside_slot: bool) -> Inside {
    Inside(INSIDE.with(|i| i.replace(inside_slot || i.get())))
}

pub struct Inside(bool);

impl Drop for Inside {
    fn drop(&mut self) {
        INSIDE.with(|i| i.set(self.0));
    }
}

/// Passes the mark on to a child process.
pub fn mark_child(cmd: &mut std::process::Command) {
    if inside() {
        cmd.env(SLOT_ENV, "1");
    }
}

/// A held slot. It goes back when the value drops, unless `hand_over` gave it to a process that lives on.
pub struct Slot {
    dir: PathBuf,
    id: String,
    kept: bool,
}

impl Slot {
    /// The slot now belongs to the process `pid` and ends with it. `note` adds fields to its entry, such as the job.
    pub fn hand_over(mut self, pid: u32, note: Value) {
        if self.id.is_empty() {
            return;
        }
        let id = self.id.clone();
        with_table(&self.dir, |running, _| {
            for r in running.iter_mut().filter(|r| r["id"].as_str() == Some(&id)) {
                r["pid"] = json!(pid);
                r["start"] = json!(crate::ask::pid_start(pid));
                for (k, v) in note.as_object().into_iter().flatten() {
                    r[k] = v.clone();
                }
            }
        });
        self.kept = true;
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if !self.kept && !self.id.is_empty() {
            with_table(&self.dir, |running, _| running.retain(|r| r["id"].as_str() != Some(&self.id)));
        }
    }
}

fn entry(kind: Kind, session: &str, label: &str) -> Value {
    static N: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    json!({"id": format!("{}-{}-{}", pid, N.fetch_add(1, Ordering::Relaxed), now()), "kind": kind.name(), "pid": pid, "start": crate::ask::pid_start(pid),
           "session": session, "label": crate::privacy::mask(&label.split_whitespace().collect::<Vec<_>>().join(" ")).0.chars().take(80).collect::<String>(), "since": now()})
}

/// The answer of a command that found no build place in `waited` seconds: it names who holds the places, so the model
/// can end a hung job instead of waiting for it again.
pub fn build_refusal(ctx: &Ctx, waited: u64) -> String {
    let mut holders = String::new();
    for e in load(&home()).0.iter().filter(|e| e["kind"].as_str() == Some(Kind::Build.name())) {
        let age = now().saturating_sub(e["since"].as_u64().unwrap_or(0));
        let command = e["label"].as_str().unwrap_or("?");
        holders.push_str(&match e["job"].as_u64() {
            Some(id) if e["root"] == json!(ctx.root) => format!("\n  job {id} ({age} s): {command}. job_read {id} shows its output, job_stop {id} ends it."),
            Some(id) => format!("\n  job {id} of {} ({age} s): {command}", e["root"].as_str().unwrap_or("?")),
            None => format!("\n  a command of another agent or session ({age} s): {command}"),
        });
    }
    if holders.is_empty() {
        holders = "\n  nobody right now: memory is short or others wait in front".to_string();
    }
    format!("NOT run. No build place of this PC was free within {waited} s. Held by:{holders}\nRun it again when a place is free. \"build_wait_secs\" in .penelope/config.json sets how long a command waits (0 = no limit).")
}

/// Takes a slot, or waits in the queue until one is free. `stop` ends the wait (the person stopped the turn); then the
/// answer is None. `on_wait` hears the place in the queue whenever it changes, 1 is next.
pub fn acquire(cfg: &Value, kind: Kind, session: &str, label: &str, stop: &dyn Fn() -> bool, on_wait: &mut dyn FnMut(usize)) -> Option<Slot> {
    let dir = home();
    let none = || Some(Slot { dir: PathBuf::new(), id: String::new(), kept: true });
    if off() {
        return none();
    }
    let limits = limits(cfg);
    let me = entry(kind, session, label);
    let id = me["id"].as_str().unwrap_or("").to_string();
    let slot = || Some(Slot { dir: dir.clone(), id: id.clone(), kept: false });
    // Nested subagents never wait for another Agent/Job slot (their parent holds a slot, so waiting could deadlock),
    // but Builds NEVER spawn subagents and MUST still queue behind `limits.builds` so parallel workers cannot flood CPU/RAM.
    if inside() && kind != Kind::Build {
        let took = with_table(&dir, |running, _| {
            let ok = room(running, kind, &limits, crate::agents::memory_gb().1);
            if ok { running.push(me.clone()); }
            ok
        });
        return if took == Some(true) { slot() } else { none() };
    }
    let mut last = 0usize;
    loop {
        if stop() {
            with_table(&dir, |_, waiting| waiting.retain(|w| w["id"].as_str() != Some(&id)));
            return None;
        }
        let place = with_table(&dir, |running, waiting| {
            if !waiting.iter().any(|w| w["id"].as_str() == Some(&id)) {
                waiting.push(me.clone());
            }
            if room(running, kind, &limits, crate::agents::memory_gb().1) && next_ticket(running, waiting, kind).as_deref() == Some(&id) {
                waiting.retain(|w| w["id"].as_str() != Some(&id));
                let mut mine = me.clone();
                mine["since"] = json!(now());
                running.push(mine);
                return 0;
            }
            1 + waiting.iter().filter(|w| w["kind"].as_str() == Some(kind.name())).position(|w| w["id"].as_str() == Some(&id)).unwrap_or(0)
        });
        match place {
            None => return none(),
            Some(0) => return slot(),
            Some(n) if n != last => {
                last = n;
                on_wait(n);
            }
            _ => {}
        }
        std::thread::sleep(POLL);
    }
}

/// The name under which the parts of one conversation share their turns. A session of the claude command has its own
/// tool process, so the process and the folder tell two sessions apart.
pub fn session_of(ctx: &Ctx) -> String {
    format!("{}@{}", std::process::id(), ctx.root.display())
}

/// The variable that names the app a job belongs to: `PID:START` of the window or the terminal interface.
pub(crate) const APP_ENV: &str = "PENELOPE_APP";

/// Called once at the start of the desktop window and of the terminal interface. Jobs started by any process below it
/// belong to it, end with it (`jobs::stop_of_app`), and are cleared away later if it crashed.
pub fn become_app() {
    std::env::set_var(APP_ENV, this_program());
}

/// `PID:START` of this process.
pub(crate) fn this_program() -> String {
    let pid = std::process::id();
    format!("{}:{}", pid, crate::ask::pid_start(pid).unwrap_or(0))
}

/// The app this process works for, as stored in the record of a job. Empty without one.
pub fn app() -> String {
    std::env::var(APP_ENV).unwrap_or_default()
}

/// True when the app `PID:START` is gone. An empty name is no app and never gone.
pub fn app_gone(app: &str) -> bool {
    let Some((pid, start)) = app.split_once(':') else { return false };
    let (Ok(pid), start) = (pid.parse::<u32>(), start.parse::<u64>().ok().filter(|s| *s > 0)) else { return false };
    !crate::ask::same_process(pid, start)
}

/// Runs a subagent in a slot. Err when the person stopped it while it waited.
pub fn agent<T>(ctx: &Ctx, label: &str, stop: &dyn Fn() -> bool, on_wait: &mut dyn FnMut(usize), f: impl FnOnce() -> T) -> Result<T, String> {
    let slot = acquire(&ctx.cfg, Kind::Agent, &session_of(ctx), label, stop, on_wait).ok_or_else(|| "stopped while it waited for a free place".to_string())?;
    let _inside = adopt(true);
    let out = f();
    drop(slot);
    Ok(out)
}

/// The state for a window or `penelope limits`: the machine, the limits, what runs and what waits.
pub fn state(ctx: &Ctx) -> Value {
    let (running, waiting) = load(&home());
    let (m, hard, l) = (machine(), limits_for(&machine()), limits(&ctx.cfg));
    let show = |l: &Limits| json!({"agents": l.agents, "builds": l.builds, "jobs": l.jobs});
    json!({"machine": {"cores": m.cores, "ram_gb": (m.ram_gb * 10.0).round() / 10.0, "speed": (m.speed * 100.0).round() / 100.0,
                       "free_gb": (crate::agents::memory_gb().1 * 10.0).round() / 10.0},
           "hard": show(&hard), "limits": show(&l), "running": running, "waiting": waiting})
}

/// `penelope limits` as text.
pub fn report(ctx: &Ctx) -> String {
    let s = state(ctx);
    let (m, l, h) = (&s["machine"], &s["limits"], &s["hard"]);
    let list = |k: &str| s[k].as_array().cloned().unwrap_or_default();
    let of = |k: &str, kind: &str| list(k).iter().filter(|e| e["kind"].as_str() == Some(kind)).count();
    let mut out = format!("{} cores, {} GB memory ({} GB free), core speed {}\n", m["cores"], m["ram_gb"], m["free_gb"], m["speed"]);
    for (kind, key, what) in [("agent", "agents", "subagents"), ("build", "builds", "builds and tests"), ("job", "jobs", "other jobs")] {
        out.push_str(&format!("{:<17} {} of {} running, {} waiting (most this PC may run: {})\n", what, of("running", kind), l[key], of("waiting", kind), h[key]));
    }
    for (k, word) in [("running", "runs"), ("waiting", "waits")] {
        for e in list(k) {
            out.push_str(&format!("  {} {:>5} s  {:<5} {}\n", word, now().saturating_sub(e["since"].as_u64().unwrap_or(0)), e["kind"].as_str().unwrap_or("?"), e["label"].as_str().unwrap_or("")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;

    fn use_home(p: &Path) {
        TEST_HOME.with(|t| *t.borrow_mut() = Some(p.to_path_buf()));
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("penelope-governor-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn the_limits_follow_the_hardware_and_never_pass_the_hard_cap() {
        let l = |cores, ram_gb, speed| { let l = limits_for(&Machine { cores, ram_gb, speed }); (l.agents, l.builds, l.jobs) };
        assert_eq!(l(2, 4.0, 0.6), (1, 1, 2), "a small laptop runs one subagent at a time");
        assert_eq!(l(4, 8.0, 1.0), (2, 1, 6));
        assert_eq!(l(8, 16.0, 1.0), (5, 1, 12));
        assert_eq!(l(16, 31.0, 1.0), (10, 3, 24));
        assert_eq!(l(128, 512.0, 1.6), (12, 4, 24), "the hard cap");
        assert!(l(8, 16.0, 0.5).0 < l(8, 16.0, 1.0).0, "a slow core lowers the limit");
    }

    #[test]
    fn the_config_lowers_a_limit_and_never_raises_it() {
        let hard = limits_for(&machine());
        assert_eq!(limits(&json!({"limits": {"agents": 1}})).agents, 1);
        assert_eq!(limits(&json!({"limits": {"agents": 999, "builds": 0}})), hard);
    }

    #[test]
    fn a_build_is_told_from_a_server() {
        for c in ["cargo build --release", "cd app && cargo test", "cargo tauri build", "npm run build", "npm ci", "./gradlew assembleRelease", "docker build -t x .",
                  "docker compose build web", "make -j8", "pytest -q", "npx tauri build", "pnpm run app:build"] {
            assert_eq!(kind_of(c), Kind::Build, "{}", c);
        }
        for c in ["npm run dev", "python3 -m http.server", "inotifywait -m .", "tail -f build.log", "cargo run", "node server.js", "docker compose up", "sleep 5"] {
            assert_eq!(kind_of(c), Kind::Job, "{}", c);
        }
    }

    #[test]
    fn short_memory_holds_new_parts_back_but_never_the_first_one() {
        let l = Limits { agents: 4, builds: 2, jobs: 4 };
        let one = vec![json!({"kind": "agent"})];
        assert!(room(&one, Kind::Build, &l, 0.2), "a running subagent does not hold back the first build");
        assert!(!room(&one, Kind::Agent, &l, 1.2) && room(&one, Kind::Agent, &l, 2.0));
        assert!(room(&one, Kind::Agent, &l, 0.0), "a system that does not tell its free memory is not held back");
    }

    #[test]
    fn the_session_with_the_fewest_running_parts_goes_first() {
        let w = |id: &str, s: &str| json!({"id": id, "kind": "agent", "session": s});
        let running = vec![w("r1", "a"), w("r2", "a"), w("r3", "b")];
        let waiting = vec![w("w1", "a"), w("w2", "b"), w("w3", "c"), w("w4", "c")];
        assert_eq!(next_ticket(&running, &waiting, Kind::Agent).as_deref(), Some("w3"));
        assert_eq!(next_ticket(&[], &waiting, Kind::Agent).as_deref(), Some("w1"));
        assert_eq!(next_ticket(&running, &waiting, Kind::Build), None);
    }

    #[test]
    fn many_sessions_share_the_slots_and_everything_runs_in_the_end() {
        let dir = temp("share");
        let cfg = json!({"limits": {"agents": 2}});
        let most = limits(&cfg).agents;
        let (now_running, peak, done, waited) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        std::thread::scope(|s| {
            for n in 0..8 {
                let (dir, cfg, now_running, peak, done, waited) = (dir.clone(), cfg.clone(), now_running.clone(), peak.clone(), done.clone(), waited.clone());
                s.spawn(move || {
                    use_home(&dir);
                    let slot = acquire(&cfg, Kind::Agent, &format!("session{}", n % 4), "part", &|| false, &mut |_| { waited.fetch_add(1, Ordering::SeqCst); }).unwrap();
                    peak.fetch_max(now_running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(60));
                    now_running.fetch_sub(1, Ordering::SeqCst);
                    drop(slot);
                    done.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(done.load(Ordering::SeqCst), 8);
        assert!(peak.load(Ordering::SeqCst) <= most, "peak {}", peak.load(Ordering::SeqCst));
        assert!(waited.load(Ordering::SeqCst) > 0);
        assert_eq!(load(&dir), (vec![], vec![]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_watcher_is_a_job_and_a_label_holds_no_key() {
        for c in ["npm run test:watch", "npm test -- --watch", "pytest -f tests", "npm run dev", "cargo watch -x test"] { assert_eq!(kind_of(c), Kind::Job, "{}", c); }
        for c in ["npm test", "cargo build --release", "pytest tests/dev"] { assert_eq!(kind_of(c), Kind::Build, "{}", c); }
        let e = entry(Kind::Job, "s", "curl -H 'Authorization: Bearer sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789' https://x.test");
        assert!(!e["label"].as_str().unwrap().contains("AbCdEfGhIjKl"), "{}", e["label"]);
    }

    #[test]
    fn a_stop_leaves_the_queue_a_dead_holder_gives_its_slot_back_and_a_nested_part_never_waits() {
        let dir = temp("stop");
        use_home(&dir);
        let cfg = json!({"limits": {"agents": 1}});
        let first = acquire(&cfg, Kind::Agent, "a", "first", &|| false, &mut |_| {}).unwrap();
        let stop = AtomicBool::new(false);
        let second = acquire(&cfg, Kind::Agent, "a", "second", &|| stop.load(Ordering::SeqCst), &mut |place| { assert_eq!(place, 1); stop.store(true, Ordering::SeqCst); });
        assert!(second.is_none());
        assert_eq!(load(&dir).1.len(), 0, "the stopped one left the queue");
        {
            let _in = adopt(true);
            assert!(acquire(&cfg, Kind::Agent, "a", "nested", &|| panic!("a nested part waited"), &mut |_| {}).is_some());
        }
        assert!(!inside());
        drop(first);
        with_table(&dir, |running, _| running.push(json!({"id": "dead", "kind": "agent", "pid": 4_194_303, "start": 1})));
        assert!(acquire(&cfg, Kind::Agent, "a", "after a crash", &|| false, &mut |_| panic!("a dead holder blocked the slot")).is_some());
        TEST_HOME.with(|t| *t.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_subagents_still_queue_for_builds_so_only_one_build_runs_at_a_time() {
        let dir = temp("nested-build");
        let cfg = json!({"limits": {"builds": 1}});
        assert_eq!(kind_of("node --test ui/"), Kind::Build);
        let (now_running, peak, waited) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        std::thread::scope(|s| {
            for n in 0..4 {
                let (dir, cfg, now_running, peak, waited) = (dir.clone(), cfg.clone(), now_running.clone(), peak.clone(), waited.clone());
                s.spawn(move || {
                    use_home(&dir);
                    let _in = adopt(true); // simulate running inside a subagent slot
                    let slot = acquire(&cfg, Kind::Build, &format!("worker-{}", n), "cargo test", &|| false, &mut |_| {
                        waited.fetch_add(1, Ordering::SeqCst);
                    }).unwrap();
                    peak.fetch_max(now_running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(80));
                    now_running.fetch_sub(1, Ordering::SeqCst);
                    drop(slot);
                });
            }
        });
        assert_eq!(peak.load(Ordering::SeqCst), 1, "at most 1 build runs even across nested subagents");
        assert!(waited.load(Ordering::SeqCst) > 0, "other subagent builds had to wait in the queue");
        assert_eq!(load(&dir), (vec![], vec![]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
