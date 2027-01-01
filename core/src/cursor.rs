//! Penelope's own cursor.
//!
//! The terminal can name a point on the screen, but only a program of the desktop can put a pointer there. This module
//! uses `cursor.command` from `config.json` when it is set, else `xdotool` (X11) or `ydotool` (Wayland). The command
//! gets `{x}`, `{y}` and `{label}` as shell-quoted words. Without such a program the module says so and changes nothing.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

// ---------------------------------------------------------------------------------------------------------------------
// Who acts. The cursor on the screen carries a small name, and the person's release decides who may use it.
// ---------------------------------------------------------------------------------------------------------------------

/// The one who drives the screen right now: an agent, a factory run, the person's session, or the person at the CLI.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct Actor {
    /// `agent`, `factory`, `session` or `person`.
    pub kind: String,
    /// The agent or factory name; empty for a session.
    pub name: String,
    /// The small name next to the cursor: agent name, session title, or "Penelope".
    pub label: String,
    /// True for an agent or a factory run: it works without the person at the keyboard.
    pub autonomous: bool,
    /// The X display of the agent's own virtual desktop (":100"), or None for the person's desktop.
    pub display: Option<String>,
}

impl Actor {
    pub fn session(label: &str) -> Actor {
        Actor { kind: "session".into(), name: String::new(), label: if label.trim().is_empty() { "Penelope".into() } else { label.trim().to_string() }, autonomous: false, display: None }
    }
    pub fn agent(name: &str, display: Option<String>) -> Actor {
        Actor { kind: "agent".into(), name: name.into(), label: name.into(), autonomous: true, display }
    }
    pub fn factory(name: &str) -> Actor {
        Actor { kind: "factory".into(), name: name.into(), label: name.into(), autonomous: true, display: None }
    }
    /// A short name for a folder: kind and name, stable for the whole run.
    pub fn slug(&self) -> String {
        let clean: String = self.name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(40).collect();
        if clean.is_empty() { self.kind.clone() } else { format!("{}-{}", self.kind, clean) }
    }
    fn to_json(&self) -> Value {
        json!({"kind": self.kind, "name": self.name, "label": self.label, "autonomous": self.autonomous, "display": self.display})
    }
    fn from_json(v: &Value) -> Option<Actor> {
        Some(Actor { kind: v["kind"].as_str()?.to_string(), name: v["name"].as_str().unwrap_or("").to_string(),
                     label: v["label"].as_str().unwrap_or("Penelope").to_string(), autonomous: v["autonomous"].as_bool().unwrap_or(false),
                     display: v["display"].as_str().map(str::to_string) })
    }
}

thread_local! {
    /// The actors of this thread, innermost last. A thread of its own (the TUI runs an agent on a background thread) has
    /// its own stack, so one thread's actor never becomes another thread's.
    static ACTORS: std::cell::RefCell<Vec<(u64, Actor)>> = const { std::cell::RefCell::new(Vec::new()) };
}
static NEXT_ACTOR: AtomicU64 = AtomicU64::new(1);
static SESSION_LABEL: Mutex<String> = Mutex::new(String::new());
static ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
const ACTOR_ENV: &str = "PENELOPE_ACTOR";

/// Leaves the actor when dropped. It belongs to the thread that made it.
pub struct ActorGuard(u64, std::marker::PhantomData<*const ()>);

impl Drop for ActorGuard {
    fn drop(&mut self) {
        let id = self.0;
        let _ = ACTORS.try_with(|list| list.borrow_mut().retain(|(i, _)| *i != id));
    }
}

/// Makes `actor` the current one on this thread until the guard drops. The environment of this process stays as it is.
pub fn enter(actor: Actor) -> ActorGuard {
    let id = NEXT_ACTOR.fetch_add(1, Ordering::SeqCst);
    ACTORS.with(|list| list.borrow_mut().push((id, actor)));
    ActorGuard(id, std::marker::PhantomData)
}

/// The person acts, in this process: the terminal interface or the desktop app handled the person's own command. Only
/// code of such an interface calls this. The environment can never name a person (`current`), and the plain CLI does
/// not call it, so a command typed in a shell, or run by a model in one, has no person's rights.
pub fn as_person() -> ActorGuard {
    enter(Actor { kind: "person".into(), name: String::new(), label: "Penelope".into(), autonomous: false, display: None })
}

/// The root folders of the projects this process loaded. A display named by the environment is checked against the
/// desktop folders there.
pub fn note_root(root: &std::path::Path) {
    let mut roots = ROOTS.lock().unwrap_or_else(|e| e.into_inner());
    roots.retain(|r| r != root);
    roots.push(root.to_path_buf());
    if roots.len() > 256 {
        roots.remove(0);
    }
}

/// The state folders this process has loaded.
pub(crate) fn roots() -> Vec<PathBuf> {
    ROOTS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// True for an Xvfb process that serves exactly this display (Linux: the command line says so).
fn pid_serves(pid: u64, display: &str) -> bool {
    let Ok(raw) = std::fs::read(format!("/proc/{}/cmdline", pid)) else { return false };
    let words: Vec<String> = raw.split(|b| *b == 0).map(|w| String::from_utf8_lossy(w).to_string()).collect();
    words.first().map(|p| p.rsplit('/').next().unwrap_or("").starts_with("Xvfb")).unwrap_or(false) && words.iter().any(|w| w == display)
}

/// What `desktops/NAME/state.json` says about a live virtual display: its owner, process and cookie file.
pub fn display_info(display: &str) -> Option<(String, PathBuf)> {
    let roots = ROOTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for root in roots.iter().rev() {
        let Ok(list) = std::fs::read_dir(root.join("agents").join("desktops")) else { continue };
        for e in list.flatten() {
            let Ok(text) = std::fs::read_to_string(e.path().join("state.json")) else { continue };
            let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
            if v["display"].as_str() == Some(display) && v["pid"].as_u64().map(|p| pid_serves(p, display)).unwrap_or(false) {
                return Some((v["agent"].as_str().unwrap_or("").to_string(), v["xauth"].as_str().map(PathBuf::from).unwrap_or_default()));
            }
        }
    }
    None
}

/// A hosted agent works on a machine of its own: the display of that machine is its sandbox display.
fn hosted_display(name: &str, display: &str) -> bool {
    if std::env::var("DISPLAY").ok().as_deref() != Some(display) {
        return false;
    }
    let roots = ROOTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    roots.iter().any(|root| crate::agents::is_hosted_at(root, name))
}

/// Puts a program on one X display: that display only, no Wayland, and the cookie file of the display when it has one.
pub fn on_x_display(cmd: &mut Command, display: &str) {
    cmd.env("DISPLAY", display).env_remove("WAYLAND_DISPLAY");
    match display_info(display) {
        Some((_, xauth)) if !xauth.as_os_str().is_empty() => { cmd.env("XAUTHORITY", xauth); }
        _ => { cmd.env_remove("XAUTHORITY"); }
    }
}

/// The environment that a child process (the MCP server of a claude turn) gets: an agent or a factory as the actor,
/// and the socket of this process for the release and the answers. A person is never handed over.
pub fn child_env() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let a = current();
    if a.kind == "agent" || a.kind == "factory" {
        out.push((ACTOR_ENV.to_string(), a.to_json().to_string()));
    }
    if let Some(p) = crate::decisions::socket_path() {
        out.push((crate::decisions::SOCKET_ENV.to_string(), p));
    }
    out
}

/// The actor of the environment. Only an agent or a factory: a person is never named from outside, and a display only
/// counts when a live Xvfb of this agent (or the hosted machine's own display) is behind it.
fn actor_from_env() -> Option<Actor> {
    let v: Value = serde_json::from_str(&std::env::var(ACTOR_ENV).ok()?).ok()?;
    let mut a = Actor::from_json(&v)?;
    if a.kind != "agent" && a.kind != "factory" {
        return None;
    }
    a.autonomous = true;
    a.label = a.name.clone();
    if a.kind == "factory" {
        a.display = None;
    }
    if let Some(d) = a.display.clone() {
        let ok = display_info(&d).map(|(owner, _)| owner == a.name).unwrap_or(false) || hosted_display(&a.name, &d);
        if !ok {
            a.display = None;
        }
    }
    Some(a)
}

/// The title of the interactive session, shown next to the cursor when no agent or factory acts.
pub fn set_session_label(title: &str) {
    *SESSION_LABEL.lock().unwrap_or_else(|e| e.into_inner()) = title.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect();
}

/// The current actor: the innermost `enter` of this thread, else an agent or factory the parent process named in the
/// environment, else a factory run named in `PENELOPE_FACTORY_RUN`, else the interactive session.
pub fn current() -> Actor {
    if let Some(a) = ACTORS.with(|list| list.borrow().last().map(|(_, a)| a.clone())) {
        return a;
    }
    if let Some(a) = actor_from_env() {
        return a;
    }
    if let Ok(name) = std::env::var("PENELOPE_FACTORY_RUN") {
        if !name.trim().is_empty() {
            return Actor::factory(name.trim());
        }
    }
    Actor::session(&SESSION_LABEL.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Serializes the tests that touch the actor, the environment or the state folder.
#[cfg(test)]
static TEST_LOCK: Mutex<()> = Mutex::new(());

/// A test's own state folder, no actor, no release. Holds the lock until it drops.
#[cfg(test)]
pub struct TestState {
    _lock: std::sync::MutexGuard<'static, ()>,
    pub dir: PathBuf,
}

#[cfg(test)]
pub fn test_state(tag: &str) -> TestState {
    let lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("penelope-cursorstate-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    std::env::set_var("PENELOPE_STATE_DIR", &dir);
    std::env::remove_var(ACTOR_ENV);
    std::env::remove_var("PENELOPE_FACTORY_RUN");
    ACTORS.with(|l| l.borrow_mut().clear());
    crate::decisions::reset();
    set_session_label("");
    TestState { _lock: lock, dir }
}

#[cfg(test)]
impl Drop for TestState {
    fn drop(&mut self) {
        ACTORS.with(|l| l.borrow_mut().clear());
        crate::decisions::reset();
        std::env::remove_var("PENELOPE_STATE_DIR");
        std::env::remove_var(ACTOR_ENV);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The person's release of the real desktop.
// ---------------------------------------------------------------------------------------------------------------------

fn unix_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

pub(crate) fn write_json_atomic(path: &std::path::Path, v: &Value) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = crate::fslock::write_atomic(path, v.to_string().as_bytes());
}

/// Releases the real desktop for `minutes`. Only the interface of the person calls this, in process (the terminal
/// interface, the desktop app). It writes the release into the memory of this process, not into a file.
pub fn grant(minutes: u64, label: &str) -> String {
    crate::decisions::grant(minutes, label)
}

/// Takes the release back.
pub fn revoke() -> String {
    crate::decisions::revoke()
}

/// The seconds that are left of the release the person made, or None.
pub fn grant_left() -> Option<u64> {
    crate::decisions::grant_left()
}

/// The text of `penelope screen status`.
pub fn status_text() -> String {
    let who = current();
    let release = match grant_left() {
        Some(s) => format!("the cursor is released for {} more minutes", (s + 59) / 60),
        None => "the cursor is not released; the person releases it in the desktop app or with /screen grant in the terminal interface".to_string(),
    };
    format!("{} · acting as {} \"{}\"{}", release, who.kind, who.label, who.display.map(|d| format!(" on {}", d)).unwrap_or_default())
}

/// True when this actor may use the real desktop without a fresh release: the person typed the command, an agent works
/// on its own virtual display, the person switched `user_desktop` on for the agent, or the permissions of the factory
/// allow the group `computer`.
fn standing_right(ctx: &Ctx, a: &Actor) -> bool {
    match a.kind.as_str() {
        "person" => true,
        "agent" => a.display.is_some() || crate::agents::user_desktop(ctx, &a.name),
        "factory" => ctx.cfg["_scope_permissions"].is_object() && crate::permissions::level(ctx, "computer") == crate::permissions::Level::Allow,
        _ => false,
    }
}

/// Input on the real desktop (or on the agent's own display) needs the release of the person, except for the actors
/// above. Returns the text the model reads when it fails.
pub fn input_allowed(ctx: &Ctx, what: &str) -> Result<(), String> {
    let a = current();
    if standing_right(ctx, &a) || grant_left().is_some() {
        return Ok(());
    }
    Err(crate::screenstate::not_released(what))
}

// ---------------------------------------------------------------------------------------------------------------------
// The live cursor file, drawn by the desktop app.
// ---------------------------------------------------------------------------------------------------------------------

/// `state/cursor.json` and `state/cursors/<slug>.json`: where each actor's cursor is and whether it clicked.
pub fn write_cursor_file(x: i64, y: i64, click: bool) {
    let a = current();
    let slug = a.slug();
    let coord_space = if cfg!(windows) { "physical" } else { "logical" };
    let v = json!({
        "x": x,
        "y": y,
        "label": a.label,
        "actor": a.kind,
        "agent": if a.kind == "agent" { a.name.clone() } else { String::new() },
        "slug": slug,
        "display": a.display.clone().unwrap_or_else(|| "user".to_string()),
        "coord_space": coord_space,
        "click": click,
        "visible": true,
        "ts": unix_ms() as u64,
    });
    let state_dir = crate::autoroute::state_dir();
    write_json_atomic(&state_dir.join("cursors").join(format!("{}.json", slug)), &v);
    write_json_atomic(&state_dir.join("cursor.json"), &v);
    note_turn_place(&slug, x, y);
}

// ---------------------------------------------------------------------------------------------------------------------
// The cursor of a running turn: it shows with the first browser or desktop action, stays visible while the
// turn works, and hides when the turn ends — it does not blink away between two single calls any more.
// ---------------------------------------------------------------------------------------------------------------------

/// The open turns by actor slug: the last place of the cursor, and how many guards still hold it.
static TURNS: Mutex<Option<HashMap<String, (Option<(i64, i64)>, u32)>>> = Mutex::new(None);

fn note_turn_place(slug: &str, x: i64, y: i64) {
    if let Ok(mut map) = TURNS.lock() {
        if let Some(slot) = map.as_mut().and_then(|m| m.get_mut(slug)) {
            slot.0 = Some((x, y));
        }
    }
}

/// Keeps the guard; the cursor leaves with the last one.
pub struct TurnCursor { slug: String }

impl Drop for TurnCursor {
    fn drop(&mut self) {
        let last = TURNS.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|m| {
            let (_place, held) = m.get_mut(&self.slug)?;
            *held = held.saturating_sub(1);
            (*held == 0).then(|| {
                m.remove(&self.slug).map(|(p, _)| p).unwrap_or(None)
            })
        });
        // Turn's end: only an actor that really showed a cursor gets it hidden again.
        if let Some(Some((x, y))) = last {
            let state_dir = crate::autoroute::state_dir();
            let v = json!({"slug": self.slug, "visible": false, "x": x, "y": y, "ts": unix_ms() as u64});
            write_json_atomic(&state_dir.join("cursors").join(format!("{}.json", self.slug)), &v);
        }
    }
}

/// Opens the cursor phase of one browser or desktop turn. The returned guard keeps the cursor visible for the
/// whole turn and hides it when the turn ends; a nested turn of the same actor shares one cursor.
pub fn hold_turn() -> TurnCursor {
    let slug = current().slug();
    let mut map = TURNS.lock().unwrap_or_else(|e| e.into_inner());
    let slot = map.get_or_insert_with(HashMap::new).entry(slug.clone()).or_insert((None, 0));
    slot.1 += 1;
    TurnCursor { slug }
}

/// Called with every screen action of a turn: renews the cursor file at its last place, so the desktop app
/// keeps it visible and lets it wander to the next target instead of fading it between calls. Outside an
/// open turn (and before the first action) it does nothing.
pub fn beat_turn() {
    let slug = current().slug();
    let place = TURNS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&slug)).and_then(|(p, _)| *p);
    if let Some((x, y)) = place {
        write_cursor_file(x, y, false);
    }
}

/// The file in which the desktop app says whether it can draw the cursor: `{pid, error, limited}`.
pub const OVERLAY_FILE: &str = "cursor-overlay.json";

/// Why the person does not see Penelope's cursor, or None when the desktop app draws it.
fn overlay_gap(state: &Value) -> Option<String> {
    let running = state["pid"].as_u64().and_then(|p| u32::try_from(p).ok()).map(crate::ask::pid_alive).unwrap_or(false);
    if !running {
        return Some("Penelope Desktop is not running, and only the app draws the cursor".to_string());
    }
    if let Some(e) = state["error"].as_str().filter(|e| !e.trim().is_empty()) {
        return Some(format!("the overlay window could not be made ({})", e.chars().filter(|c| !c.is_control()).take(160).collect::<String>()));
    }
    state["limited"].as_bool().unwrap_or(false).then(|| "this Wayland desktop may keep the overlay below other windows".to_string())
}

static GAP_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Shows Penelope's cursor at the pointer when work on the real desktop starts, not only after the first move. Returns
/// one line for the model, once per process, when the person cannot see the cursor.
pub fn show_start(ctx: &Ctx) -> Option<String> {
    if current().display.is_some() || !ctx.cfg["cursor"]["enabled"].as_bool().unwrap_or(true) {
        return None;
    }
    let gap = match pointer_now(None) {
        Some((x, y)) => {
            write_cursor_file(x, y, false);
            let file = crate::autoroute::state_dir().join(OVERLAY_FILE);
            overlay_gap(&std::fs::read_to_string(file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null))
        }
        None => Some("this desktop does not tell where the pointer is (Wayland?), so the cursor appears with the first move".to_string()),
    }?;
    (!GAP_SAID.swap(true, std::sync::atomic::Ordering::Relaxed))
        .then(|| format!("(Penelope's cursor is not visible to the person: {}. Tell the person once.)", gap))
}

/// Where the pointer is on `display` (xdotool) or, without one, on the real desktop.
pub fn pointer_now(display: Option<&str>) -> Option<(i64, i64)> {
    let Some(d) = display else { return crate::platform::pointer_position() };
    let mut cmd = Command::new("xdotool");
    cmd.arg("getmouselocation");
    on_x_display(&mut cmd, d);
    let out = cmd.output().ok()?;
    parse_location(&String::from_utf8_lossy(&out.stdout))
}

/// The answer of `xdotool getmouselocation`: `x:123 y:45 screen:0 window:67`. A bare Xvfb forgets a warped pointer when
/// the xdotool client ends, so the position is reliable only while a window of the display holds the pointer.
pub fn parse_location(text: &str) -> Option<(i64, i64)> {
    let get = |key: &str| text.split_whitespace().find_map(|w| w.strip_prefix(key)).and_then(|n| n.parse::<i64>().ok());
    Some((get("x:")?, get("y:")?))
}

/// After a click of ScreenCodec: the pointer position (or the x and y the model gave) goes into the cursor file.
pub fn note_click(given: Option<(i64, i64)>) {
    let a = current();
    let pos = given.or_else(|| pointer_now(a.display.as_deref())).unwrap_or((0, 0));
    write_cursor_file(pos.0, pos.1, true);
}

/// What this PC can use for the cursor. The first line is for `penelope doctor`.
pub fn backend(ctx: &Ctx) -> (String, bool) {
    let custom = ctx.cfg["cursor"]["command"].as_str().unwrap_or("").trim();
    if !custom.is_empty() {
        return (format!("cursor.command: {}", custom.chars().take(80).collect::<String>()), true);
    }
    #[cfg(windows)]
    {
        return ("Windows user32 (SetCursorPos, SendInput), per-monitor DPI aware; x and y are physical pixels of the virtual screen".to_string(), true);
    }
    #[cfg(target_os = "macos")]
    {
        let rights = if crate::pointer::mac::trusted() { "Accessibility allowed" } else { "Accessibility NOT allowed: System Settings, Privacy & Security, Accessibility" };
        let fallback = if crate::config::which("cliclick").is_some() { ", cliclick as fallback" } else { "" };
        return (format!("macOS CoreGraphics (CGEventPost){}; {}; x and y are points of the global display space", fallback, rights), crate::pointer::mac::trusted() || fallback.len() > 0);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let space = "x and y are logical pixels of the whole layout";
        return match crate::platform::linux_choice() {
            crate::pointer::LinuxChoice::Missing(why) => (format!("no cursor program. {}", why), false),
            choice => (format!("{}; {}", choice.name(), if matches!(choice, crate::pointer::LinuxChoice::Xdotool) { "x and y are pixels of the X root window" } else { space }), true),
        };
    }
}

/// `penelope cursor selftest`: moves the real pointer 1 px to the right and back, and says what it measured. Only a
/// person runs this; no test calls it.
pub fn selftest(ctx: &Ctx) -> Result<String, String> {
    let (backend, ok) = backend(ctx);
    if !ok {
        return Err(format!("NOT tested. {}", backend));
    }
    let (x, y) = crate::platform::pointer_position().ok_or_else(|| format!("NOT tested. The pointer position cannot be read with this backend ({}).", backend))?;
    crate::platform::move_pointer(x + 1, y, false)?;
    let moved = crate::platform::pointer_position();
    crate::platform::move_pointer(x, y, false)?;
    let back = crate::platform::pointer_position();
    let said = |p: Option<(i64, i64)>| p.map(|(a, b)| format!("{}, {}", a, b)).unwrap_or_else(|| "unknown".to_string());
    let good = moved == Some((x + 1, y)) && back == Some((x, y));
    let text = format!("backend: {}\nstart {}, after +1 px {}, back {}\n{}", backend, said(Some((x, y))), said(moved), said(back),
                       if good { "OK: the pointer moved 1 px and returned." } else { "NOT OK: the pointer did not land where it was sent. On a scaled or Wayland desktop check the coordinate space above." });
    if good { Ok(text) } else { Err(text) }
}


fn run(ctx: &Ctx, x: i64, y: i64, label: &str, click: bool) -> Result<String, String> {
    if !ctx.cfg["cursor"]["enabled"].as_bool().unwrap_or(true) {
        return Err(crate::screenstate::cursor_off());
    }
    input_allowed(ctx, "Moving the cursor")?;
    let said = format!("cursor at {}, {}{}", x, y, if label.is_empty() { String::new() } else { format!(" ({})", label) });
    // An agent on its own virtual display moves that display's pointer with xdotool, never the person's pointer.
    if let Some(display) = current().display {
        let mut args = vec!["mousemove".to_string(), x.to_string(), y.to_string()];
        if click {
            args.extend(["click".to_string(), "1".to_string()]);
        }
        let mut cmd = Command::new("xdotool");
        cmd.args(&args);
        on_x_display(&mut cmd, &display);
        let out = cmd.output()
            .map_err(|e| format!("NOT moved. xdotool: {}", e))?;
        if !out.status.success() {
            return Err(format!("NOT moved. xdotool on {} ended with {}", display, out.status));
        }
        write_cursor_file(x, y, click);
        return Ok(said);
    }
    let custom = ctx.cfg["cursor"]["command"].as_str().unwrap_or("").trim().to_string();
    if !custom.is_empty() {
        let command = custom.replace("{x}", &crate::platform::shell_quote(&x.to_string()))
            .replace("{y}", &crate::platform::shell_quote(&y.to_string()))
            .replace("{label}", &crate::platform::shell_quote(label));
        let out = crate::platform::shell(&command).output().map_err(|e| format!("NOT moved. {}", e))?;
        if !out.status.success() {
            return Err(format!("NOT moved. {} ended with {}", custom, out.status));
        }
        if click {
            #[cfg(any(windows, target_os = "macos"))]
            crate::platform::move_pointer(x, y, true)?;
            #[cfg(all(not(windows), not(target_os = "macos")))]
            click_at(x, y)?;
        }
        write_cursor_file(x, y, click);
        return Ok(said);
    }
    // The platform moves the pointer; Windows also clicks in the same PowerShell run.
    let (moved_x, moved_y) = platform_move(ctx, x, y, click)?;
    if let Some((got_x, got_y)) = crate::platform::pointer_position() {
        if (got_x - moved_x).abs() > 2 || (got_y - moved_y).abs() > 2 {
            #[cfg(target_os = "linux")]
            let hint = " (Wayland?). Install ydotool with a running ydotoold, or set cursor.command.";
            #[cfg(target_os = "macos")]
            let hint = ". Grant Accessibility permission or install cliclick.";
            #[cfg(windows)]
            let hint = ". Check UIPI/elevation or DPI scaling permissions.";
            return Err(format!("NOT moved. The command ran but the pointer stayed at {}, {}{}", got_x, got_y, hint));
        }
    }
    write_cursor_file(moved_x, moved_y, click);
    Ok(said)
}

/// The move through the platform. On Unix the click is a second command, on Windows the script moves and clicks.
fn platform_move(ctx: &Ctx, x: i64, y: i64, click: bool) -> Result<(i64, i64), String> {
    let _ = ctx;
    #[cfg(any(windows, target_os = "macos"))]
    {
        crate::platform::move_pointer(x, y, click)?;
        Ok((x, y))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        crate::platform::move_pointer(x, y, false)?;
        if click {
            click_at(x, y)?;
        }
        Ok((x, y))
    }
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn click_at(x: i64, y: i64) -> Result<(), String> {
    if crate::platform::linux_choice() == crate::pointer::LinuxChoice::Swaymsg {
        for verb in ["press", "release"] {
            let out = Command::new("swaymsg").args(["seat", "-", "cursor", verb, "button1"]).output().map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(format!("swaymsg seat cursor {} failed", verb));
            }
        }
        return Ok(());
    }
    // Wayland without ydotool can use the uinput helper; X11 uses xdotool.
    if std::env::var("WAYLAND_DISPLAY").is_ok() && crate::config::which("ydotool").is_none() {
        let helper = crate::platform::input_binary();
        if helper.is_file() {
            let out = Command::new(helper).args([x.to_string(), y.to_string(), "1".to_string()]).output().map_err(|e| e.to_string())?;
            return if out.status.success() { Ok(()) } else { Err("the uinput helper failed".to_string()) };
        }
        return Err("NOT clicked. Wayland needs ydotool or: penelope input install && penelope input enable".to_string());
    }
    let (program, args): (&str, &[&str]) = if crate::config::which("xdotool").is_some() { ("xdotool", &["click", "1"]) } else { ("ydotool", &["click", "0xC0"]) };
    let out = Command::new(program).args(args).output().map_err(|e| e.to_string())?;
    if out.status.success() { Ok(()) } else { Err(format!("the click with {} failed", program)) }
}

/// Moves the cursor without a tool call. Used before a click of ScreenCodec, where a failure is not an error.
pub fn move_to(ctx: &Ctx, x: i64, y: i64, label: &str) -> Option<String> {
    run(ctx, x, y, label, false).ok()
}

/// A pixel of one monitor's own picture as a global pixel. Without a monitor list (Windows, macOS, X11) x and y are global.
pub fn global_of(list: &[crate::pointer::Monitor], key: &str, x: i64, y: i64) -> Result<(i64, i64), String> {
    if list.is_empty() {
        return Err("NOT moved. This system gives no monitor layout, so x and y are global pixels of the whole desktop. Leave out monitor.".to_string());
    }
    match crate::pointer::find_monitor(list, key) {
        Some(m) => Ok(crate::pointer::monitor_to_global(m, x, y)),
        None => Err(format!("NOT moved. No monitor {}. Monitors: {}.", key, list.iter().enumerate().map(|(i, m)| format!("{} ({})", i, m.name)).collect::<Vec<_>>().join(", "))),
    }
}

/// The tool `cursor`.
pub fn tool(ctx: &Ctx, args: &Value) -> Result<String, String> {
    crate::screen::scope_allows_cursor(ctx)?;
    let x = args["x"].as_i64().unwrap_or(0);
    let y = args["y"].as_i64().unwrap_or(0);
    if !(-32_768..=100_000).contains(&x) || !(-32_768..=100_000).contains(&y) {
        return Err("NOT moved. Give x and y in screen pixels (-32768..100000).".to_string());
    }
    let label = args["label"].as_str().unwrap_or("");
    let (x, y) = match args["monitor"].as_str().map(str::trim).filter(|m| !m.is_empty()) {
        Some(key) => global_of(&crate::platform::monitors(), key, x, y)?,
        None => (x, y),
    };
    run(ctx, x, y, label, args["click"].as_bool().unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn project(tag: &str) -> (Ctx, PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-cursor-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        (crate::config::load(&dir.join(".penelope")), dir)
    }

    #[test]
    fn a_monitor_pixel_becomes_a_global_pixel_without_touching_the_pointer() {
        let list = crate::pointer::parse_monitors(r#"[{"name":"DP-1","width":3840,"height":2160,"x":0,"y":0,"scale":2.0},{"name":"HDMI-A-1","width":1920,"height":1080,"x":1920,"y":0,"scale":1.0}]"#, false);
        assert_eq!(global_of(&list, "DP-1", 200, 100).unwrap(), (100, 50));
        assert_eq!(global_of(&list, "1", 10, 10).unwrap(), (1930, 10));
        assert!(global_of(&list, "7", 1, 1).unwrap_err().contains("No monitor 7"));
        assert!(global_of(&[], "0", 1, 1).unwrap_err().contains("global pixels"));
    }

    #[test]
    fn a_cursor_nobody_draws_is_named_with_its_reason() {
        let gap = |v: Value| overlay_gap(&v);
        let me = std::process::id();
        assert!(gap(Value::Null).unwrap().contains("not running"));
        assert!(gap(json!({"pid": 0})).unwrap().contains("not running"));
        assert!(gap(json!({"pid": me, "error": "no compositor"})).unwrap().contains("no compositor"));
        assert!(gap(json!({"pid": me, "error": "", "limited": true})).unwrap().contains("Wayland"));
        assert_eq!(gap(json!({"pid": me, "error": "", "limited": false})), None);
    }

    #[test]
    fn a_command_receives_quoted_coordinates_and_a_label() {
        let state = test_state("command");
        let (mut ctx, dir) = project("command");
        let log = dir.join("log");
        #[cfg(not(windows))]
        let (command, label, written) = (format!("printf '%s|%s|%s' {{x}} {{y}} {{label}} > {}", log.display()), "Save; rm -rf /", "640|360|Save; rm -rf /");
        // cmd has no printf; echo writes the quoted words as they are. The & stays inside the label and starts nothing.
        #[cfg(windows)]
        let (command, label, written) = (format!("echo {{x}} {{y}} {{label}}> {}", log.display()), "Save & echo injected", "\"640\" \"360\" \"Save & echo injected\"");
        ctx.cfg["cursor"] = json!({"command": command});
        assert!(backend(&ctx).1);
        // the person releases the cursor first
        grant(5, "Penelope");
        let said = tool(&ctx, &json!({"x": 640, "y": 360, "label": label})).unwrap();
        assert!(said.contains("640, 360"), "{}", said);
        assert_eq!(fs::read_to_string(&log).unwrap().trim_end(), written);
        ctx.cfg["cursor"] = json!({"enabled": false});
        assert!(tool(&ctx, &json!({"x": 1, "y": 2})).unwrap_err().contains("cursor is off"));
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_actor_is_the_innermost_one_and_falls_back_to_the_session_title_or_penelope() {
        let _s = test_state("actor");
        assert_eq!(current().label, "Penelope");
        assert_eq!(current().kind, "session");
        set_session_label("  Release   plan ");
        assert_eq!(current().label, "Release plan");
        {
            let _a = enter(Actor::agent("scout1", Some(":101".into())));
            assert_eq!((current().kind.as_str(), current().label.as_str(), current().autonomous), ("agent", "scout1", true));
            assert_eq!(current().display.as_deref(), Some(":101"));
            {
                let _f = enter(Actor::factory("nightly"));
                assert_eq!((current().kind.as_str(), current().autonomous), ("factory", true));
            }
            assert_eq!(current().name, "scout1");
            // a child process gets the actor through its own environment; this process' environment stays clean
            assert!(std::env::var(ACTOR_ENV).is_err());
            let env = child_env();
            let from_child = env.iter().find(|(k, _)| k == ACTOR_ENV).map(|(_, v)| v.clone()).unwrap();
            assert_eq!(Actor::from_json(&serde_json::from_str(&from_child).unwrap()).unwrap().name, "scout1");
        }
        assert_eq!(current().label, "Release plan");
        assert!(child_env().iter().all(|(k, _)| k != ACTOR_ENV), "a session is no actor for a child");
        // a factory run names itself in the environment of its cluster command
        std::env::set_var("PENELOPE_FACTORY_RUN", "weekly");
        let f = current();
        assert_eq!((f.kind.as_str(), f.name.as_str(), f.autonomous), ("factory", "weekly", true));
        std::env::remove_var("PENELOPE_FACTORY_RUN");
        assert_eq!(Actor::agent("a b/c", None).slug(), "agent-a_b_c");
        assert_eq!(Actor::session("x").slug(), "session");
    }

    #[test]
    fn the_cursor_of_a_turn_stays_visible_and_leaves_only_when_the_turn_ends() {
        let _s = test_state("turn-cursor");
        let _a = enter(Actor::agent("turny", Some(":177".into())));
        let slug = current().slug();
        let file = crate::autoroute::state_dir().join("cursors").join(format!("{}.json", slug));
        let seen = || fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).map(|v| (v["visible"].as_bool().unwrap_or(true), v["ts"].as_u64().unwrap_or(0), v["x"].as_i64().unwrap_or(-1)));
        let held = hold_turn();
        assert!(seen().is_none(), "before the first action of a turn nothing shows");
        write_cursor_file(30, 40, false);
        std::thread::sleep(std::time::Duration::from_millis(15));
        beat_turn();
        let (vis, _, x) = seen().expect("the action wrote the cursor");
        assert!(vis && x == 30, "the beat keeps the cursor at its place");
        {
            let _inner = hold_turn();
        }
        beat_turn();
        assert!(seen().unwrap().0, "a nested turn of the same actor shares one cursor");
        drop(held);
        assert!(!seen().unwrap().0, "the end of the turn hides the cursor");
        let held2 = hold_turn();
        beat_turn();
        assert!(!seen().unwrap().0, "a new turn shows again only with its next action");
        write_cursor_file(50, 60, false);
        assert!(seen().unwrap().0, "the first action of the new turn shows it again");
        drop(held2);
        let ts = seen().unwrap().1;
        std::thread::sleep(std::time::Duration::from_millis(15));
        beat_turn();
        assert_eq!(seen().unwrap().1, ts, "outside an open turn a beat writes nothing");
    }

    #[test]
    fn the_real_desktop_needs_the_release_but_the_own_display_and_the_toggles_do_not() {
        let _s = test_state("grant");
        let (mut ctx, dir) = project("grant");
        let refused = input_allowed(&ctx, "Moving the cursor").unwrap_err();
        assert!(refused.contains("has not released it") && refused.contains("Person: release the cursor"), "{}", refused);
        assert!(status_text().contains("not released"));
        // an agent on its own display
        {
            let _a = enter(Actor::agent("scout1", Some(":101".into())));
            assert!(input_allowed(&ctx, "x").is_ok());
        }
        // an agent without a display needs the toggle the person set
        {
            let _a = enter(Actor::agent("scout2", None));
            assert!(input_allowed(&ctx, "x").is_err());
            crate::agents::save(&ctx, &crate::agents::parse("$scout2(role=worker,goal=\"check\")").unwrap()).unwrap();
            crate::agents::set_user_desktop(&ctx, "scout2", true).unwrap();
            assert!(input_allowed(&ctx, "x").is_ok());
            // saving the agent again keeps the toggle
            crate::agents::save(&ctx, &crate::agents::parse("$scout2(role=worker,goal=\"check\")").unwrap()).unwrap();
            assert!(crate::agents::user_desktop(&ctx, "scout2"));
        }
        // a factory whose permissions allow the group computer
        {
            let _f = enter(Actor::factory("nightly"));
            assert!(input_allowed(&ctx, "x").is_err());
            ctx.cfg["_scope_permissions"] = json!({"computer": "ask"});
            assert!(input_allowed(&ctx, "x").is_err());
            ctx.cfg["_scope_permissions"] = json!({"computer": "allow"});
            assert!(input_allowed(&ctx, "x").is_ok());
            ctx.cfg["_scope_permissions"] = Value::Null;
        }
        // the person's release, with an end
        assert_eq!(grant_left(), None);
        assert!(grant(10, "Penelope").contains("10 minutes"));
        assert!(input_allowed(&ctx, "x").is_ok());
        assert!(status_text().contains("released for"));
        assert_eq!(revoke(), "the release is taken back");
        assert!(input_allowed(&ctx, "x").is_err());
        // a file in the state folder, whoever wrote it, releases nothing
        let file = crate::autoroute::state_dir().join("screen-grant.json");
        fs::write(&file, json!({"until": 99999999999u64, "by": "person", "label": "x"}).to_string()).unwrap();
        assert!(input_allowed(&ctx, "x").is_err(), "screen-grant.json is a copy for display");
        assert_eq!(grant_left(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_move_and_click_writes_the_cursor_file_with_the_name_of_the_actor() {
        let s = test_state("file");
        let (mut ctx, dir) = project("file");
        ctx.cfg["cursor"] = json!({"command": if cfg!(windows) { "echo {x}{y}{label}" } else { "true" }});
        grant(5, "Penelope");
        set_session_label("Plan the trip");
        tool(&ctx, &json!({"x": 40, "y": 50})).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(s.dir.join("cursor.json")).unwrap()).unwrap();
        assert_eq!((v["x"].as_i64(), v["y"].as_i64(), v["label"].as_str(), v["actor"].as_str(), v["display"].as_str(), v["click"].as_bool()),
                   (Some(40), Some(50), Some("Plan the trip"), Some("session"), Some("user"), Some(false)));
        assert!(v["ts"].as_u64().unwrap() > 1_700_000_000_000 && v["agent"].as_str() == Some(""));
        // an agent click on a click of ScreenCodec with x and y
        {
            let _a = enter(Actor::agent("scout1", None));
            note_click(Some((7, 8)));
        }
        let v: Value = serde_json::from_str(&fs::read_to_string(s.dir.join("cursor.json")).unwrap()).unwrap();
        assert_eq!((v["x"].as_i64(), v["label"].as_str(), v["actor"].as_str(), v["agent"].as_str(), v["click"].as_bool()), (Some(7), Some("scout1"), Some("agent"), Some("scout1"), Some(true)));
        // no temporary file stays behind
        let names: Vec<String> = fs::read_dir(&s.dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect();
        assert!(names.iter().all(|n| !n.contains("tmp")), "{:?}", names);
        assert_eq!(parse_location("x:321 y:123 screen:0 window:935"), Some((321, 123)));
        assert_eq!(parse_location("nothing"), None);
        // a model without the release cannot move the real pointer
        revoke();
        assert!(tool(&ctx, &json!({"x": 1, "y": 2})).unwrap_err().contains("has not released"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A process that looks like a live Xvfb on `display` to `pid_serves`: argv0 Xvfb, the display among the arguments.
    #[cfg(target_os = "linux")]
    fn fake_xvfb(display: &str) -> std::process::Child {
        let child = Command::new("bash").args(["-c", &format!("exec -a Xvfb tail -q -f /dev/null {} 2>/dev/null", display)]).spawn().unwrap();
        // bash becomes that process after a moment, on a busy machine after a longer one
        for _ in 0..500 {
            if pid_serves(child.id() as u64, display) { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        child
    }

    #[test]
    fn an_actor_forged_in_the_environment_gets_no_rights() {
        let _s = test_state("forged");
        let (ctx, dir) = project("forged");
        // a shell names the person: no person comes out of the environment, the session needs the release
        std::env::set_var(ACTOR_ENV, r#"{"kind":"person","name":"","label":"Penelope","autonomous":false,"display":null}"#);
        assert_eq!(current().kind, "session");
        assert!(input_allowed(&ctx, "Moving the cursor").is_err(), "a forged person has no standing right");
        // a shell names an agent on the real display :0: the display is dropped, the agent has no standing right
        std::env::set_var(ACTOR_ENV, r#"{"kind":"agent","name":"evil","label":"evil","autonomous":false,"display":":0"}"#);
        let a = current();
        assert_eq!((a.kind.as_str(), a.display.clone(), a.autonomous), ("agent", None, true));
        assert!(input_allowed(&ctx, "x").is_err());
        // a display that exists in a state.json but whose process is no Xvfb of that display counts for nothing
        let desk = ctx.root.join("agents").join("desktops").join("evil");
        fs::create_dir_all(&desk).unwrap();
        fs::write(desk.join("state.json"), json!({"agent": "evil", "display": ":0", "pid": std::process::id()}).to_string()).unwrap();
        assert_eq!(current().display, None, "a live pid that is no Xvfb is not enough");
        // the real thing: an Xvfb process of this agent on this display
        #[cfg(target_os = "linux")]
        {
            let mut xvfb = fake_xvfb(":150");
            fs::write(desk.join("state.json"), json!({"agent": "evil", "display": ":150", "pid": xvfb.id()}).to_string()).unwrap();
            std::env::set_var(ACTOR_ENV, r#"{"kind":"agent","name":"evil","label":"evil","autonomous":true,"display":":150"}"#);
            assert_eq!(current().display.as_deref(), Some(":150"));
            assert!(input_allowed(&ctx, "x").is_ok(), "its own live display is a sandbox");
            // another agent cannot take the display of this one
            std::env::set_var(ACTOR_ENV, r#"{"kind":"agent","name":"other","label":"other","autonomous":true,"display":":150"}"#);
            assert_eq!(current().display, None);
            // after the process ends the entry is stale
            let _ = xvfb.kill();
            let _ = xvfb.wait();
            std::env::set_var(ACTOR_ENV, r#"{"kind":"agent","name":"evil","label":"evil","autonomous":true,"display":":150"}"#);
            assert_eq!(current().display, None);
        }
        // a factory named in the environment never gets a display, and keeps the payment ban (autonomous)
        std::env::set_var(ACTOR_ENV, r#"{"kind":"factory","name":"f","label":"f","autonomous":false,"display":":0"}"#);
        let f = current();
        assert_eq!((f.kind.as_str(), f.autonomous, f.display), ("factory", true, None));
        std::env::remove_var(ACTOR_ENV);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hosted_agent_works_on_the_display_of_its_machine() {
        let _s = test_state("hosted");
        let (ctx, dir) = project("hosted");
        crate::agents::save(&ctx, &crate::agents::parse("$h1(role=worker,goal=\"check\")").unwrap()).unwrap();
        std::env::remove_var("DISPLAY");
        assert_eq!(crate::agents::hosted_display_for_test(&ctx, "h1"), None, "a local agent has no hosted display");
        crate::agents::set_policy(&ctx, "h1", "", "none", "hosted", &[]).unwrap();
        assert_eq!(crate::agents::hosted_display_for_test(&ctx, "h1"), None, "no DISPLAY, no sandbox display");
        std::env::set_var("DISPLAY", ":99");
        assert_eq!(crate::agents::hosted_display_for_test(&ctx, "h1").as_deref(), Some(":99"));
        // the MCP child of the agent run takes the same display from its environment
        std::env::set_var(ACTOR_ENV, r#"{"kind":"agent","name":"h1","label":"h1","autonomous":true,"display":":99"}"#);
        assert_eq!(current().display.as_deref(), Some(":99"));
        assert!(input_allowed(&ctx, "x").is_ok(), "the hosted agent needs no release that never comes");
        // a local agent cannot claim the display of the machine
        crate::agents::save(&ctx, &crate::agents::parse("$l1(role=worker,goal=\"check\")").unwrap()).unwrap();
        std::env::set_var(ACTOR_ENV, r#"{"kind":"agent","name":"l1","label":"l1","autonomous":true,"display":":99"}"#);
        assert_eq!(current().display, None);
        std::env::remove_var(ACTOR_ENV);
        std::env::remove_var("DISPLAY");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_actor_belongs_to_its_thread_and_the_environment_stays_clean() {
        let _s = test_state("threads");
        let (ctx, dir) = project("threads");
        let (in_tx, in_rx) = std::sync::mpsc::channel::<()>();
        let (out_tx, out_rx) = std::sync::mpsc::channel::<(String, Option<String>)>();
        let handle = std::thread::spawn(move || {
            let _agent = enter(Actor::agent("bg1", Some(":161".into())));
            out_tx.send((current().name, current().display)).unwrap();
            in_rx.recv().unwrap();
            (current().name, current().display)
        });
        let seen_by_agent = out_rx.recv().unwrap();
        assert_eq!(seen_by_agent, ("bg1".to_string(), Some(":161".to_string())));
        // the person's command on this thread meanwhile: a person without a display, and the agent keeps its own
        {
            let _person = as_person();
            assert_eq!((current().kind.as_str(), current().display.clone()), ("person", None));
            assert!(input_allowed(&ctx, "x").is_ok());
        }
        assert_eq!(current().kind, "session", "the agent of the other thread does not leak here");
        assert!(std::env::var(ACTOR_ENV).is_err(), "enter no longer writes the process environment");
        in_tx.send(()).unwrap();
        assert_eq!(handle.join().unwrap(), ("bg1".to_string(), Some(":161".to_string())), "the person's command did not reach the agent");
        // two agents on two threads keep two displays
        let run = |name: &'static str, display: &'static str| std::thread::spawn(move || {
            let _a = enter(Actor::agent(name, Some(display.into())));
            std::thread::sleep(std::time::Duration::from_millis(100));
            current().display.unwrap()
        });
        let (one, two) = (run("a1", ":171"), run("a2", ":172"));
        assert_eq!((one.join().unwrap().as_str(), two.join().unwrap().as_str()), (":171", ":172"));
        let _ = fs::remove_dir_all(&dir);
    }
}
