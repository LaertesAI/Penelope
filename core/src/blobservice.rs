//! Persistent Blobs and teams: an own process per Blob or team that outlives Penelope and starts again at logon.
//!
//! The switch is stored in the registry (`persist` of the Blob or team), which no model may write; only the person flips
//! it, in the window or with `penelope agents persist NAME on|off`. The process is `penelope agents serve NAME` (or
//! `teams serve NAME`): a systemd user service, a launchd agent or a Windows logon task. It holds `service.lock`, runs
//! the tasks of the Blob, takes messages from the window and the terminal through `service/inbox`, keeps its virtual
//! desktop alive and works within a daily limit in EUR. A question it cannot answer waits in `asks_dir()` until the
//! person answers in the window or on the web page. Nothing here answers one.

use crate::agentchat::{agent_dir, utc_day_from_epoch};
use crate::blobtasks::Host;
use crate::config::Ctx;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_DAILY_EUR: f64 = 1.0;
const ASK_TIMEOUT_SECS: u64 = 86_400;

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Blob(String),
    Team(String),
}

impl Target {
    pub fn name(&self) -> &str {
        match self {
            Target::Blob(n) | Target::Team(n) => n,
        }
    }
    fn kind(&self) -> &'static str {
        match self {
            Target::Blob(_) => "blob",
            Target::Team(_) => "team",
        }
    }
    pub fn dir(&self, ctx: &Ctx) -> PathBuf {
        match self {
            Target::Blob(n) => agent_dir(ctx, n),
            Target::Team(n) => crate::teams::team_dir(ctx, n),
        }
    }
    fn record(&self, ctx: &Ctx) -> Option<Value> {
        match self {
            Target::Blob(n) => crate::agents::entry(ctx, n),
            Target::Team(n) => crate::teams::load(ctx, n),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Persist {
    pub on: bool,
    pub daily_eur: f64,
    /// Stopped from the web page: the process stays, its tasks wait.
    pub paused: bool,
}

pub fn persist_of(ctx: &Ctx, t: &Target) -> Persist {
    let p = t.record(ctx).map(|r| r["persist"].clone()).unwrap_or(Value::Null);
    Persist { on: p["on"] == true, daily_eur: p["daily_eur"].as_f64().filter(|e| *e > 0.0).unwrap_or(DEFAULT_DAILY_EUR), paused: p["paused"] == true }
}

fn store(ctx: &Ctx, t: &Target, p: &Persist) -> Result<(), String> {
    let v = json!({"on": p.on, "daily_eur": p.daily_eur, "paused": p.paused});
    match t {
        Target::Blob(n) => crate::agents::patch_entry(ctx, n, |e| e["persist"] = v),
        Target::Team(n) => crate::teams::patch(ctx, n, |e| e["persist"] = v),
    }
}

pub fn set_paused(ctx: &Ctx, t: &Target, paused: bool) -> Result<(), String> {
    store(ctx, t, &Persist { paused, ..persist_of(ctx, t) })
}

/// What it means, said before the switch is turned on.
pub fn meaning(lang: crate::i18n::Lang) -> &'static str {
    crate::i18n::pick(lang,
        "It keeps running after you close Penelope and starts again when you log in; only switching the PC off stops it. It works within the daily limit.",
        "Er läuft weiter, wenn du Penelope schließt, und startet beim Anmelden wieder; nur ein ausgeschalteter PC hält ihn an. Er arbeitet im Tageslimit.",
        "Sigue funcionando al cerrar Penelope y arranca al iniciar sesión; solo apagar el PC lo detiene. Trabaja dentro del límite diario.")
}

// ---------------------------------------------------------------------------------------------------------------------
// The unit of the operating system
// ---------------------------------------------------------------------------------------------------------------------

/// The files and programs of the service manager. Tests put a double in; nothing else differs.
pub trait System {
    fn write(&self, path: &Path, body: &str) -> Result<(), String>;
    fn remove(&self, path: &Path);
    fn run(&self, argv: &[String]) -> Result<(), String>;
}

pub struct RealSystem;

impl System for RealSystem {
    fn write(&self, path: &Path, body: &str) -> Result<(), String> {
        if let Some(d) = path.parent() {
            fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        fs::write(path, crate::bots::file_bytes(body)).map_err(|e| format!("cannot write {}: {}", path.display(), e))
    }
    fn remove(&self, path: &Path) {
        let _ = fs::remove_file(path);
    }
    fn run(&self, argv: &[String]) -> Result<(), String> {
        let out = std::process::Command::new(&argv[0]).args(&argv[1..]).output().map_err(|e| format!("cannot start {}: {}", argv[0], e))?;
        if !out.status.success() {
            return Err(format!("{} failed: {}", argv.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Os {
    Linux,
    Mac,
    Windows,
}

pub fn this_os() -> Os {
    if cfg!(target_os = "macos") {
        Os::Mac
    } else if cfg!(windows) {
        Os::Windows
    } else {
        Os::Linux
    }
}

/// `penelope-blob-NAME-1a2b3c4d`: the last part keeps the units of two project folders apart.
pub fn unit_name(ctx: &Ctx, t: &Target) -> String {
    let hash = crate::brief::sha256_hex(ctx.root.to_string_lossy().as_bytes());
    let name: String = t.name().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    format!("penelope-{}-{}-{}", t.kind(), name, &hash[..8])
}

pub fn unit_file(os: Os, unit: &str) -> PathBuf {
    let home = crate::platform::home();
    match os {
        Os::Linux => home.join(".config/systemd/user").join(format!("{}.service", unit)),
        Os::Mac => home.join("Library/LaunchAgents").join(format!("ai.laertes.{}.plist", unit)),
        Os::Windows => crate::platform::penelope_home().join(format!("{}.xml", unit)),
    }
}

fn serve_args(ctx: &Ctx, t: &Target) -> Vec<String> {
    let group = if matches!(t, Target::Blob(_)) { "agents" } else { "teams" };
    vec!["--root".into(), ctx.root.display().to_string(), group.into(), "serve".into(), t.name().into()]
}

pub fn unit_text(os: Os, ctx: &Ctx, t: &Target, exe: &str, path_env: &str) -> String {
    let unit = unit_name(ctx, t);
    let workdir = ctx.root.parent().unwrap_or(&ctx.root).display().to_string();
    let args = serve_args(ctx, t);
    let xml = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    match os {
        Os::Linux => {
            // systemd expands % and, inside quotes, backslashes.
            let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$"));
            format!("[Unit]\nDescription=Penelope persistent {} {}\nAfter=network-online.target\nStartLimitIntervalSec=0\n\n[Service]\nType=simple\nExecStart={} {}\nWorkingDirectory={}\nEnvironment={}\nRestart=on-failure\nRestartSec=15\nTimeoutStopSec=30\n\n[Install]\nWantedBy=default.target\n",
                    t.kind(), t.name(), q(exe), args.iter().map(|a| q(a)).collect::<Vec<_>>().join(" "), workdir.replace('%', "%%"), q(&format!("PATH={}", path_env)))
        }
        Os::Mac => format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>ai.laertes.{}</string>\n  <key>ProgramArguments</key><array>{}</array>\n  <key>WorkingDirectory</key><string>{}</string>\n  <key>EnvironmentVariables</key><dict><key>PATH</key><string>{}</string></dict>\n  <key>RunAtLoad</key><true/>\n  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n  <key>ThrottleInterval</key><integer>30</integer>\n</dict>\n</plist>\n",
                           unit, std::iter::once(exe.to_string()).chain(args).map(|a| format!("<string>{}</string>", xml(&a))).collect::<String>(), xml(&workdir), xml(path_env)),
        Os::Windows => format!("<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n  <Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers>\n  <Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure><ExecutionTimeLimit>PT0S</ExecutionTimeLimit></Settings>\n  <Actions Context=\"Author\"><Exec><Command>{}</Command><Arguments>{}</Arguments><WorkingDirectory>{}</WorkingDirectory></Exec></Actions>\n</Task>\n",
                               xml(exe), xml(&args.iter().map(|a| format!("\"{}\"", a)).collect::<Vec<_>>().join(" ")), xml(&workdir)),
    }
}

fn start_commands(os: Os, unit: &str, file: &Path) -> Vec<Vec<String>> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let path = file.display().to_string();
    match os {
        Os::Linux => vec![s(&["systemctl", "--user", "daemon-reload"]), s(&["systemctl", "--user", "enable", "--now", &format!("{}.service", unit)])],
        Os::Mac => vec![s(&["launchctl", "load", "-w", &path])],
        Os::Windows => vec![s(&["schtasks", "/Create", "/TN", unit, "/XML", &path, "/F"]), s(&["schtasks", "/Run", "/TN", unit])],
    }
}

fn stop_commands(os: Os, unit: &str, file: &Path) -> Vec<Vec<String>> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    match os {
        Os::Linux => vec![s(&["systemctl", "--user", "disable", "--now", &format!("{}.service", unit)])],
        Os::Mac => vec![s(&["launchctl", "unload", "-w", &file.display().to_string()])],
        Os::Windows => vec![s(&["schtasks", "/End", "/TN", unit]), s(&["schtasks", "/Delete", "/TN", unit, "/F"])],
    }
}

/// Turns the switch on: stores it, writes the unit and starts it. When the service manager refuses, it is off again.
pub fn switch_on(ctx: &Ctx, system: &dyn System, t: &Target, daily_eur: f64) -> Result<(), String> {
    if t.record(ctx).is_none() {
        return Err(format!("no stored {} '{}'", t.kind(), t.name()));
    }
    if !(daily_eur > 0.0 && daily_eur <= 1000.0) {
        return Err("A persistent Blob needs a daily limit above 0 and up to 1000 EUR.".to_string());
    }
    let os = this_os();
    let unit = unit_name(ctx, t);
    let file = unit_file(os, &unit);
    let exe = crate::platform::installed_exe().map_or_else(crate::platform::self_exe, Ok)?;
    store(ctx, t, &Persist { on: true, daily_eur, paused: false })?;
    let path_env = std::env::var("PATH").unwrap_or_default();
    let started = system.write(&file, &unit_text(os, ctx, t, &exe.display().to_string(), &path_env))
        .and_then(|()| start_commands(os, &unit, &file).iter().try_for_each(|c| system.run(c)));
    if let Err(e) = started {
        let _ = switch_off(ctx, system, t);
        return Err(e);
    }
    Ok(())
}

/// Turns the switch off, stops and removes the unit. The running process also sees the switch and ends itself.
pub fn switch_off(ctx: &Ctx, system: &dyn System, t: &Target) -> Result<(), String> {
    let p = persist_of(ctx, t);
    store(ctx, t, &Persist { on: false, paused: false, ..p })?;
    let os = this_os();
    let unit = unit_name(ctx, t);
    let file = unit_file(os, &unit);
    let mut failed = None;
    for c in stop_commands(os, &unit, &file) {
        if let Err(e) = system.run(&c) {
            failed = Some(e);
        }
    }
    system.remove(&file);
    match failed {
        Some(e) if running(ctx, t) => Err(e),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Limits, state, talking to the running instance
// ---------------------------------------------------------------------------------------------------------------------

/// Whether an instance of this Blob or team holds its lock.
pub fn running(ctx: &Ctx, t: &Target) -> bool {
    crate::agentchat::lock_alive(&t.dir(ctx).join("service.lock"))
}

fn inside(ctx: &Ctx) -> bool {
    ctx.cfg["_instance"] == true
}

/// Whether a message to this Blob belongs to its instance instead of this process.
pub(crate) fn forwards(ctx: &Ctx, name: &str) -> bool {
    !inside(ctx) && running(ctx, &Target::Blob(name.to_string()))
}

pub(crate) fn serves_team(ctx: &Ctx, team: &str) -> bool {
    !inside(ctx) && running(ctx, &Target::Team(team.to_string()))
}

/// What is left of the daily limit; None for a Blob or team that is not persistent.
pub fn left(ctx: &Ctx, t: &Target, now: u64) -> Option<f64> {
    let p = persist_of(ctx, t);
    p.on.then(|| p.daily_eur - crate::agentchat::spent_for_period_on_day(&t.dir(ctx).join("service"), "daily", &utc_day_from_epoch(now)))
}

pub(crate) fn daily_left(ctx: &Ctx, name: &str, now: u64) -> Option<f64> {
    left(ctx, &Target::Blob(name.to_string()), now)
}

pub fn book(ctx: &Ctx, t: &Target, eur: f64, now: u64) {
    if eur > 0.0 && persist_of(ctx, t).on {
        crate::agentchat::record_spend_on_day(&t.dir(ctx).join("service"), "daily", eur, &utc_day_from_epoch(now));
    }
}

fn epoch() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Where the questions of the instances wait: outside every workspace, so no model can write an answer there.
pub fn asks_dir() -> PathBuf {
    crate::autoroute::state_dir().join("blob-asks")
}

fn job_id() -> String {
    format!("{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0))
}

fn put_job(ctx: &Ctx, t: &Target, job: Value) -> Result<String, String> {
    let dir = t.dir(ctx).join("service").join("inbox");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let id = job_id();
    crate::fslock::write_atomic(&dir.join(format!("{}.json", id)), job.to_string().as_bytes()).map_err(|e| e.to_string())?;
    Ok(id)
}

/// Asks the running instance to stop what it does now. False when none runs.
pub fn stop_instance(ctx: &Ctx, t: &Target) -> bool {
    running(ctx, t) && put_job(ctx, t, json!({"op": "stop"})).is_ok()
}

/// Has the instance run one task now.
pub fn request_run(ctx: &Ctx, name: &str, task: &str) -> Result<(), String> {
    put_job(ctx, &Target::Blob(name.to_string()), json!({"op": "run", "task": task})).map(|_| ())
}

/// Gives a message of the person to the instance of the Blob and waits for its answer.
pub fn forward(ctx: &Ctx, name: &str, text: &str, cancel: Option<&AtomicBool>) -> Result<String, String> {
    let t = Target::Blob(name.to_string());
    let id = put_job(ctx, &t, json!({"op": "message", "text": text}))?;
    let done = t.dir(ctx).join("service").join("done").join(format!("{}.json", id));
    let mut stopped = false;
    let mut gone_since: Option<Instant> = None;
    loop {
        if let Ok(raw) = fs::read_to_string(&done) {
            let _ = fs::remove_file(&done);
            let v: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            let text = v["text"].as_str().unwrap_or("").to_string();
            return if v["ok"] == true { Ok(text) } else { Err(text) };
        }
        if !stopped && cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            stopped = stop_instance(ctx, &t);
        }
        match (running(ctx, &t), gone_since) {
            (true, _) => gone_since = None,
            (false, None) => gone_since = Some(Instant::now()),
            (false, Some(since)) if since.elapsed() > Duration::from_secs(5) => {
                let _ = fs::remove_file(t.dir(ctx).join("service").join("inbox").join(format!("{}.json", id)));
                return Err(format!("The persistent instance of ${} ended before it answered.", name));
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The instance
// ---------------------------------------------------------------------------------------------------------------------

pub struct Pace {
    pub poll: Duration,
    /// How often due tasks and waiting team lines are looked at.
    pub tick: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Pace { poll: Duration::from_millis(400), tick: Duration::from_secs(10) }
    }
}

/// What the instance of `t` sets in its own process before anything else: where questions wait.
pub fn instance_env() -> Vec<(&'static str, String)> {
    let dir = asks_dir().display().to_string();
    vec![("PENELOPE_ASK_DIR", dir.clone()), ("PENELOPE_APPROVE_DIR", dir)]
}

fn stop_on_signal() -> &'static AtomicBool {
    static STOP: AtomicBool = AtomicBool::new(false);
    #[cfg(unix)]
    {
        extern "C" fn handler(_: i32) {
            STOP.store(true, Ordering::SeqCst);
        }
        extern "C" {
            fn signal(signum: i32, handler: usize) -> usize;
        }
        // SIGINT and SIGTERM: the service manager and Ctrl+C end the instance in order.
        unsafe {
            signal(2, handler as *const () as usize);
            signal(15, handler as *const () as usize);
        }
    }
    &STOP
}

/// `penelope agents|teams persist|serve NAME ...`, the same for the terminal and for the program of the window.
/// `group` is `agents` or `teams`, `args` starts with `persist` or `serve`.
pub fn command(ctx: &Ctx, group: &str, args: &[String]) -> Result<String, String> {
    let verb = args.first().map(String::as_str).unwrap_or("");
    let name = args.get(1).map(String::as_str).unwrap_or("").trim_start_matches('$').to_lowercase();
    if name.is_empty() {
        return Err(format!("usage: penelope {} persist NAME [on|off] [--daily-eur 1]  |  serve NAME", group));
    }
    let t = if group.starts_with("team") { Target::Team(name) } else { Target::Blob(name) };
    let lang = crate::i18n::of(&ctx.cfg);
    match (verb, args.get(2).map(String::as_str)) {
        ("serve", _) => {
            for (k, v) in instance_env() {
                std::env::set_var(k, v);
            }
            serve(ctx, &t, Arc::new(crate::blobtasks::RealHost), stop_on_signal(), Pace::default()).map(|()| String::new())
        }
        ("persist", Some("on")) => {
            use std::io::IsTerminal;
            // Only the person: a command a model starts has no terminal and carries its actor.
            if !std::io::stdin().is_terminal() || std::env::var_os("PENELOPE_ACTOR").is_some() {
                return Err("NOT run. Only you can make a Blob persistent: run this in your own terminal.".to_string());
            }
            let eur = match args.iter().position(|a| a == "--daily-eur") {
                Some(i) => args.get(i + 1).and_then(|v| v.parse().ok()).ok_or("--daily-eur needs a number")?,
                None => DEFAULT_DAILY_EUR,
            };
            switch_on(ctx, &RealSystem, &t, eur)?;
            Ok(format!("{} is persistent, at most {:.2} EUR a day. {}", t.name(), eur, meaning(lang)))
        }
        ("persist", Some("off")) => {
            switch_off(ctx, &RealSystem, &t)?;
            Ok(format!("{} is no longer persistent.", t.name()))
        }
        ("persist", None) => {
            if t.record(ctx).is_none() {
                return Err(format!("no stored {} '{}'", t.kind(), t.name()));
            }
            let p = persist_of(ctx, &t);
            Ok(format!("{}: persistent {}, {:.2} EUR a day, instance {}{}", t.name(), if p.on { "on" } else { "off" }, p.daily_eur,
                       if running(ctx, &t) { "running" } else { "not running" }, if p.paused { ", paused" } else { "" }))
        }
        _ => Err(format!("usage: penelope {} persist NAME [on|off]", group)),
    }
}

/// Runs the instance until `stop` is set or the switch is turned off.
pub fn serve(ctx: &Ctx, t: &Target, host: Arc<dyn Host>, stop: &AtomicBool, pace: Pace) -> Result<(), String> {
    if !persist_of(ctx, t).on {
        return Err(format!("{} '{}' is not persistent. Switch it on first.", t.kind(), t.name()));
    }
    let dir = t.dir(ctx);
    let _lock = crate::agentchat::claim_file(&dir, "service.lock")?.ok_or_else(|| format!("An instance of {} already runs.", t.name()))?;
    let service = dir.join("service");
    for sub in ["inbox", "done"] {
        let _ = fs::create_dir_all(service.join(sub));
    }
    let _ = fs::create_dir_all(asks_dir());
    let mut ctx = ctx.clone();
    ctx.cfg["_instance"] = json!(true);
    ctx.cfg["_ask_person"] = json!(true);
    ctx.cfg["ask"]["timeout_secs"] = json!(ASK_TIMEOUT_SECS);

    let display: Arc<Mutex<Option<String>>> = Arc::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let (jobs, queue) = mpsc::channel::<(String, Value)>();
    let worker = {
        let (ctx, t, display, cancel, service, tick) = (ctx.clone(), t.clone(), display.clone(), cancel.clone(), service.clone(), pace.tick);
        std::thread::spawn(move || work(&ctx, &t, &*host, &queue, &cancel, &display, &service, tick))
    };

    // With the window closed one instance keeps the web page informed and takes its orders.
    let bridge_stop = Arc::new(AtomicBool::new(false));
    if ctx.cfg["_no_bridge"] != true {
        let (ctx, stop) = (ctx.clone(), bridge_stop.clone());
        std::thread::spawn(move || crate::blobremote::bridge(ctx, stop));
    }
    let mut desktop: Option<crate::screen::VirtualDisplay> = None;
    let mut retry_desktop = Instant::now();
    let mut beat = Instant::now() - Duration::from_secs(60);
    while !stop.load(Ordering::SeqCst) && persist_of(&ctx, t).on && !worker.is_finished() {
        if beat.elapsed() >= Duration::from_secs(15) {
            beat = Instant::now();
            // The lock counts as stale after six hours, so it is written again.
            let _ = fs::write(dir.join("service.lock"), format!("{}:{}", std::process::id(), epoch()));
            let _ = fs::write(service.join("beat.json"), json!({"pid": std::process::id(), "t": epoch(), "display": *display.lock().unwrap_or_else(|e| e.into_inner())}).to_string());
        }
        if let Target::Blob(name) = t {
            let wanted = crate::agents::wants_virtual_display(&ctx, name);
            if desktop.as_mut().is_some_and(|d| !wanted || !d.alive()) {
                desktop = None;
                *display.lock().unwrap_or_else(|e| e.into_inner()) = None;
                beat = Instant::now() - Duration::from_secs(60);
            }
            if wanted && desktop.is_none() && Instant::now() >= retry_desktop {
                retry_desktop = Instant::now() + Duration::from_secs(15);
                match crate::screen::VirtualDisplay::start(&ctx, name) {
                    Ok(d) => {
                        *display.lock().unwrap_or_else(|e| e.into_inner()) = Some(d.display.clone());
                        desktop = Some(d);
                        beat = Instant::now() - Duration::from_secs(60);
                    }
                    Err(e) => eprintln!("penelope: virtual desktop of {}: {}", name, e),
                }
            }
        }
        for file in fs::read_dir(service.join("inbox")).into_iter().flatten().flatten().map(|e| e.path()) {
            if file.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let id = file.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
            let Ok(job) = serde_json::from_str::<Value>(&fs::read_to_string(&file).unwrap_or_default()) else { continue };
            let _ = fs::remove_file(&file);
            if job["op"] == "stop" {
                cancel.store(true, Ordering::SeqCst);
                crate::blobtasks::stop(&ctx, t.name());
            } else {
                let _ = jobs.send((id, job));
            }
        }
        std::thread::sleep(pace.poll);
    }
    cancel.store(true, Ordering::SeqCst);
    crate::blobtasks::stop(&ctx, t.name());
    bridge_stop.store(true, Ordering::SeqCst);
    drop(jobs);
    let crashed = worker.join().is_err();
    drop(desktop);
    let _ = fs::remove_file(service.join("beat.json"));
    if crashed {
        return Err("the worker of the instance ended unexpectedly".to_string());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn work(ctx: &Ctx, t: &Target, host: &dyn Host, queue: &mpsc::Receiver<(String, Value)>, cancel: &Arc<AtomicBool>, display: &Mutex<Option<String>>, service: &Path, tick: Duration) {
    let mut next_tick = Instant::now();
    loop {
        let job = queue.recv_timeout(Duration::from_millis(200));
        if matches!(job, Err(mpsc::RecvTimeoutError::Disconnected)) {
            return;
        }
        let mut c = ctx.clone();
        if let Some(d) = display.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            c.cfg["_held_display"] = json!(d);
        }
        if let Ok((id, job)) = job {
            cancel.store(false, Ordering::SeqCst);
            match (job["op"].as_str(), t) {
                (Some("message"), Target::Blob(name)) => {
                    let answer = match left(&c, t, epoch()) {
                        Some(l) if l <= 0.0 => Err("NOT run. The daily limit of this persistent Blob is used up.".to_string()),
                        _ => crate::governor::agent(&c, name, &|| cancel.load(Ordering::SeqCst), &mut |_| {}, || {
                            crate::agentchat::send_message_report(&c, name, job["text"].as_str().unwrap_or(""), Some(cancel.as_ref()), &mut |_| {})
                        })
                        .and_then(|r| r),
                    };
                    let v = match answer {
                        Ok(r) => {
                            book(&c, t, r.eur, epoch());
                            json!({"ok": true, "text": r.text})
                        }
                        Err(e) => json!({"ok": false, "text": e}),
                    };
                    let _ = crate::fslock::write_atomic(&service.join("done").join(format!("{}.json", id)), v.to_string().as_bytes());
                }
                (Some("run"), Target::Blob(name)) => {
                    crate::blobtasks::run(host, &c, name, job["task"].as_str().unwrap_or(""), epoch(), cancel.clone());
                }
                _ => {}
            }
            continue;
        }
        if Instant::now() < next_tick || persist_of(&c, t).paused {
            continue;
        }
        next_tick = Instant::now() + tick;
        cancel.store(false, Ordering::SeqCst);
        match t {
            Target::Blob(name) => {
                crate::blobtasks::tick(host, &c, &|n| n == name, epoch(), cancel);
            }
            Target::Team(name) => {
                if left(&c, t, epoch()).is_none_or(|l| l > 0.0) {
                    match crate::agentchat::pump_team(&c, name, 6, Some(cancel.as_ref()), &mut |_| {}) {
                        Ok(rep) => book(&c, t, rep["eur"].as_f64().unwrap_or(0.0), epoch()),
                        Err(e) => eprintln!("penelope: team {}: {}", name, e),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentchat::tests::{project, say, store as stored};
    use crate::blobtasks::tests::Fake;

    /// Records what would be written and run. No unit reaches the machine.
    #[derive(Default)]
    struct Recorded {
        files: Mutex<Vec<(PathBuf, String)>>,
        ran: Mutex<Vec<String>>,
        refuse: bool,
    }

    impl System for Recorded {
        fn write(&self, path: &Path, body: &str) -> Result<(), String> {
            self.files.lock().unwrap().push((path.to_path_buf(), body.to_string()));
            Ok(())
        }
        fn remove(&self, path: &Path) {
            self.ran.lock().unwrap().push(format!("rm {}", path.display()));
        }
        fn run(&self, argv: &[String]) -> Result<(), String> {
            self.ran.lock().unwrap().push(argv.join(" "));
            if self.refuse { Err("no user bus".into()) } else { Ok(()) }
        }
    }

    #[test]
    fn the_switch_needs_a_limit_and_is_off_again_when_the_service_manager_refuses() {
        let (ctx, _) = project("persist", vec![]);
        stored(&ctx, &["ann"]);
        let t = Target::Blob("ann".into());
        let system = Recorded::default();
        assert!(switch_on(&ctx, &system, &t, 0.0).is_err());
        assert!(system.files.lock().unwrap().is_empty());
        switch_on(&ctx, &system, &t, 2.0).unwrap();
        assert_eq!(persist_of(&ctx, &t), Persist { on: true, daily_eur: 2.0, paused: false });
        crate::agents::save(&ctx, &crate::agents::parse("$ann(role=lead)").unwrap()).unwrap();
        assert!(persist_of(&ctx, &t).on, "saving the settings keeps the switch");
        let (file, body) = system.files.lock().unwrap()[0].clone();
        assert!(file.to_string_lossy().contains(&unit_name(&ctx, &t)) && body.contains("serve") && body.contains("ann"), "{}", body);
        switch_off(&ctx, &system, &t).unwrap();
        assert!(!persist_of(&ctx, &t).on);
        assert!(system.ran.lock().unwrap().iter().any(|c| c.starts_with("rm ")));
        let refusing = Recorded { refuse: true, ..Default::default() };
        assert!(switch_on(&ctx, &refusing, &t, 1.0).is_err());
        assert!(!persist_of(&ctx, &t).on);
    }

    #[test]
    fn every_system_restarts_the_instance_and_quotes_the_paths() {
        let (mut ctx, _) = project("units", vec![]);
        ctx.root = PathBuf::from("/home/a/My Papers/.penelope");
        let t = Target::Team("web".into());
        let linux = unit_text(Os::Linux, &ctx, &t, "/opt/pene lope", "/usr/bin");
        assert!(linux.contains("ExecStart=\"/opt/pene lope\" \"--root\" \"/home/a/My Papers/.penelope\" \"teams\" \"serve\" \"web\"\n"), "{}", linux);
        assert!(linux.contains("Restart=on-failure\nRestartSec=15") && linux.contains("WantedBy=default.target"));
        let mac = unit_text(Os::Mac, &ctx, &t, "/opt/penelope", "/usr/bin");
        assert!(mac.contains("<key>SuccessfulExit</key><false/>") && mac.contains("<string>serve</string><string>web</string>"));
        let win = unit_text(Os::Windows, &ctx, &t, "C:\\p.exe", "");
        assert!(win.contains("<LogonTrigger>") && win.contains("<RestartOnFailure>"));
    }

    #[test]
    fn no_tool_of_a_model_reaches_the_switch() {
        let (ctx, _) = project("modelswitch", vec![]);
        stored(&ctx, &["ann"]);
        for line in ["penelope agents persist ann on", "penelope teams persist web on", "penelope agents serve ann"] {
            assert!(crate::protect::self_call_refusal(line).is_some(), "{}", line);
        }
        let spec = crate::agents::parse("$bo(role=worker, persist=on)");
        if let Ok(spec) = spec {
            crate::agents::save(&ctx, &spec).unwrap();
            assert!(!persist_of(&ctx, &Target::Blob("bo".into())).on);
        }
    }

    #[test]
    fn the_instance_runs_the_task_and_answers_a_message_until_the_switch_is_off() {
        let (mut ctx, seen) = project("instance", vec![say("Hello from the instance.")]);
        ctx.cfg["_no_bridge"] = json!(true);          // no test talks to the account server
        stored(&ctx, &["ann"]);
        let t = Target::Blob("ann".into());
        let system = Recorded::default();
        crate::blobtasks::save(&ctx, "ann", crate::blobtasks::Task { kind: "schedule".into(), every: Some("20m".into()), prompt: "look".into(), ..Default::default() }, 100).unwrap();
        switch_on(&ctx, &system, &t, 1.0).unwrap();
        let host = Arc::new(Fake::default());
        let stop = Arc::new(AtomicBool::new(false));
        let instance = {
            let (ctx, t, host, stop) = (ctx.clone(), t.clone(), host.clone(), stop.clone());
            std::thread::spawn(move || serve(&ctx, &t, host, &stop, Pace { poll: Duration::from_millis(20), tick: Duration::from_millis(50) }))
        };
        let until = Instant::now() + Duration::from_secs(20);
        while !(running(&ctx, &t) && !host.turns.lock().unwrap().is_empty()) {
            assert!(Instant::now() < until, "the instance did not run the due task");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(serve(&ctx, &t, host.clone(), &stop, Pace::default()).unwrap_err().contains("already runs"));
        // The window sends its message to the instance instead of running a second turn.
        let answer = crate::agentchat::send_message(&ctx, "ann", "are you there?", None, &mut |_| {}).unwrap();
        assert_eq!(answer, "Hello from the instance.");
        assert_eq!(seen.lock().unwrap().len(), 1);
        switch_off(&ctx, &system, &t).unwrap();
        instance.join().unwrap().unwrap();
        assert!(!running(&ctx, &t));
        assert_eq!(crate::agentchat::conversation(&ctx, "ann", 20).iter().filter(|i| i["role"] == "report").count(), 1);
    }

    #[test]
    fn a_used_up_daily_limit_stops_tasks_and_names_the_setting() {
        let (ctx, _) = project("limit", vec![]);
        stored(&ctx, &["ann"]);
        let t = Target::Blob("ann".into());
        switch_on(&ctx, &Recorded::default(), &t, 0.5).unwrap();
        crate::blobtasks::save(&ctx, "ann", crate::blobtasks::Task { kind: "schedule".into(), every: Some("20m".into()), prompt: "look".into(), ..Default::default() }, 100).unwrap();
        let now = 10 * 86_400;
        book(&ctx, &t, 0.6, now);
        let host = Fake::default();
        let item = crate::blobtasks::run(&host, &ctx, "ann", "t1", now, Default::default()).unwrap();
        assert_eq!(item["error"]["setting"], "limit", "{}", item);
        assert!(host.turns.lock().unwrap().is_empty());
        assert!(left(&ctx, &t, now + 86_400).unwrap() > 0.4, "the next day starts fresh");
    }
}
