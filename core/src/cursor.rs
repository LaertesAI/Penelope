//! Penelope's own cursor.
//!
//! The terminal can name a point on the screen, but only a program of the desktop can put a pointer there. This module
//! uses `cursor.command` from `config.json` when it is set, else `xdotool` (X11) or `ydotool` (Wayland). The command
//! gets `{x}`, `{y}` and `{label}` as shell-quoted words. Without such a program the module says so and changes nothing.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

// ---------------------------------------------------------------------------------------------------------------------
// Who acts. The cursor on the screen carries a small name, and the person's release decides who may use it.
// ---------------------------------------------------------------------------------------------------------------------

/// The one who drives the screen right now: an agent, a factory run, the person's session, or the person at the CLI.
#[derive(Clone, Debug, PartialEq)]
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

static ACTORS: Mutex<Vec<(u64, Actor)>> = Mutex::new(Vec::new());
static NEXT_ACTOR: AtomicU64 = AtomicU64::new(1);
static SESSION_LABEL: Mutex<String> = Mutex::new(String::new());
const ACTOR_ENV: &str = "PENELOPE_ACTOR";

/// Leaves the actor when dropped. Children of this process (the MCP server of a claude turn) inherit the actor through
/// the environment.
pub struct ActorGuard(u64);

impl Drop for ActorGuard {
    fn drop(&mut self) {
        let top = {
            let mut list = ACTORS.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(|(id, _)| *id != self.0);
            list.last().map(|(_, a)| a.clone())
        };
        export_env(top.as_ref());
    }
}

fn export_env(actor: Option<&Actor>) {
    match actor {
        Some(a) => std::env::set_var(ACTOR_ENV, a.to_json().to_string()),
        None => std::env::remove_var(ACTOR_ENV),
    }
}

/// Makes `actor` the current one until the guard drops.
pub fn enter(actor: Actor) -> ActorGuard {
    let id = NEXT_ACTOR.fetch_add(1, Ordering::SeqCst);
    export_env(Some(&actor));
    ACTORS.lock().unwrap_or_else(|e| e.into_inner()).push((id, actor));
    ActorGuard(id)
}

/// The person typed this command at a terminal: the release is not needed. Without a terminal (a model that ran
/// `penelope cursor` in a shell) the actor stays what it was.
pub fn as_person() -> Option<ActorGuard> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        Some(enter(Actor { kind: "person".into(), name: String::new(), label: "Penelope".into(), autonomous: false, display: None }))
    } else {
        None
    }
}

/// The title of the interactive session, shown next to the cursor when no agent or factory acts.
pub fn set_session_label(title: &str) {
    *SESSION_LABEL.lock().unwrap_or_else(|e| e.into_inner()) = title.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect();
}

/// The current actor: the innermost `enter`, else the actor a parent process exported, else a factory run named in
/// `PENELOPE_FACTORY_RUN`, else the interactive session.
pub fn current() -> Actor {
    if let Some((_, a)) = ACTORS.lock().unwrap_or_else(|e| e.into_inner()).last() {
        return a.clone();
    }
    if let Some(a) = std::env::var(ACTOR_ENV).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| Actor::from_json(&v)) {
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
    ACTORS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    set_session_label("");
    TestState { _lock: lock, dir }
}

#[cfg(test)]
impl Drop for TestState {
    fn drop(&mut self) {
        ACTORS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        std::env::remove_var("PENELOPE_STATE_DIR");
        std::env::remove_var(ACTOR_ENV);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The person's release of the real desktop.
// ---------------------------------------------------------------------------------------------------------------------

fn grant_path() -> PathBuf {
    crate::autoroute::state_dir().join("screen-grant.json")
}

fn unix_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

fn write_json_atomic(path: &std::path::Path, v: &Value) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = crate::fslock::write_atomic(path, v.to_string().as_bytes());
}

/// Releases the real desktop for `minutes`. Written by `penelope screen grant` and by the desktop app.
pub fn grant(minutes: u64, label: &str) -> String {
    let until = (unix_ms() / 1000) as u64 + minutes.clamp(1, 24 * 60) * 60;
    write_json_atomic(&grant_path(), &json!({"until": until, "by": "person", "label": label}));
    format!("the cursor is released for {} minutes", minutes.clamp(1, 24 * 60))
}

/// Takes the release back.
pub fn revoke() -> String {
    let existed = std::fs::remove_file(grant_path()).is_ok();
    if existed { "the release is taken back".to_string() } else { "there was no release".to_string() }
}

/// The seconds that are left of a valid release made by the person, or None.
pub fn grant_left() -> Option<u64> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(grant_path()).ok()?).ok()?;
    if v["by"].as_str() != Some("person") {
        return None;
    }
    let until = v["until"].as_u64()?;
    let now = (unix_ms() / 1000) as u64;
    (until > now).then(|| until - now)
}

/// The text of `penelope screen status`.
pub fn status_text() -> String {
    let who = current();
    let release = match grant_left() {
        Some(s) => format!("the cursor is released for {} more minutes", (s + 59) / 60),
        None => "the cursor is not released; the person releases it with `penelope screen grant`".to_string(),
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
    Err(format!("NOT done. {} needs the cursor, and the person has not released it. Ask the person to release the cursor \
                 (in the desktop app, or: penelope screen grant), then try again.", what))
}

// ---------------------------------------------------------------------------------------------------------------------
// The live cursor file, drawn by the desktop app.
// ---------------------------------------------------------------------------------------------------------------------

/// `state/cursor.json`: where the cursor is, who moves it, and whether this was a click.
pub fn write_cursor_file(x: i64, y: i64, click: bool) {
    let a = current();
    let v = json!({"x": x, "y": y, "label": a.label, "actor": a.kind, "agent": if a.kind == "agent" { a.name.clone() } else { String::new() },
                   "display": a.display.clone().unwrap_or_else(|| "user".to_string()), "click": click, "ts": unix_ms() as u64});
    write_json_atomic(&crate::autoroute::state_dir().join("cursor.json"), &v);
}

/// Where the pointer is on `display` (xdotool) or, without one, on the real desktop.
pub fn pointer_now(display: Option<&str>) -> Option<(i64, i64)> {
    let Some(d) = display else { return crate::platform::pointer_position() };
    let out = Command::new("xdotool").arg("getmouselocation").env("DISPLAY", d).env_remove("WAYLAND_DISPLAY").output().ok()?;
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
        if let Some(p) = crate::config::which("powershell") {
            return (format!("Windows pointer via PowerShell: {}", p.display()), true);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(p) = crate::config::which("cliclick") {
            return (format!("cliclick: {}", p.display()), true);
        }
        if std::path::Path::new("/usr/bin/python3").is_file() {
            return ("macOS Quartz through /usr/bin/python3".to_string(), true);
        }
    }
    if std::env::var("WAYLAND_DISPLAY").is_ok() {
        if let Some(p) = crate::config::which("hyprctl") {
            return (format!("hyprctl native Wayland cursor: {}", p.display()), true);
        }
    }
    if let Some(p) = crate::config::which("xdotool") {
        return (format!("xdotool: {}", p.display()), true);
    }
    if let Some(p) = crate::config::which("ydotool") {
        return (format!("ydotool: {}", p.display()), true);
    }
    ("no cursor program: set cursor.command, or install xdotool, ydotool or cliclick".to_string(), false)
}

fn run(ctx: &Ctx, x: i64, y: i64, label: &str, click: bool) -> Result<String, String> {
    if !ctx.cfg["cursor"]["enabled"].as_bool().unwrap_or(true) {
        return Err("NOT moved. The cursor is off (cursor.enabled).".to_string());
    }
    input_allowed(ctx, "Moving the cursor")?;
    let said = format!("cursor at {}, {}{}", x, y, if label.is_empty() { String::new() } else { format!(" ({})", label) });
    // An agent on its own virtual display moves that display's pointer with xdotool, never the person's pointer.
    if let Some(display) = current().display {
        let mut args = vec!["mousemove".to_string(), x.to_string(), y.to_string()];
        if click {
            args.extend(["click".to_string(), "1".to_string()]);
        }
        let out = Command::new("xdotool").args(&args).env("DISPLAY", &display).env_remove("WAYLAND_DISPLAY").output()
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
            return Err(format!("NOT moved. The command ran but the pointer stayed at {}, {} (Wayland?). Install ydotool with a running ydotoold, or set cursor.command.", got_x, got_y));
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

/// The tool `cursor`.
pub fn tool(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let x = args["x"].as_i64().unwrap_or(0);
    let y = args["y"].as_i64().unwrap_or(0);
    if !(0..=100_000).contains(&x) || !(0..=100_000).contains(&y) {
        return Err("NOT moved. Give x and y in screen pixels.".to_string());
    }
    let label = args["label"].as_str().unwrap_or("");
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
            // a child process reads the actor from the environment
            let from_env = std::env::var(ACTOR_ENV).unwrap();
            assert_eq!(Actor::from_json(&serde_json::from_str(&from_env).unwrap()).unwrap().name, "scout1");
        }
        assert_eq!(current().label, "Release plan");
        assert!(std::env::var(ACTOR_ENV).is_err());
        // a factory run names itself in the environment of its cluster command
        std::env::set_var("PENELOPE_FACTORY_RUN", "weekly");
        let f = current();
        assert_eq!((f.kind.as_str(), f.name.as_str(), f.autonomous), ("factory", "weekly", true));
        std::env::remove_var("PENELOPE_FACTORY_RUN");
        assert_eq!(Actor::agent("a b/c", None).slug(), "agent-a_b_c");
        assert_eq!(Actor::session("x").slug(), "session");
    }

    #[test]
    fn the_real_desktop_needs_the_release_but_the_own_display_and_the_toggles_do_not() {
        let _s = test_state("grant");
        let (mut ctx, dir) = project("grant");
        let refused = input_allowed(&ctx, "Moving the cursor").unwrap_err();
        assert!(refused.contains("has not released it") && refused.contains("Ask the person"), "{}", refused);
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
        fs::write(grant_path(), json!({"until": 5, "by": "person", "label": "x"}).to_string()).unwrap();
        assert!(input_allowed(&ctx, "x").is_err(), "an old release is no release");
        fs::write(grant_path(), json!({"until": 99999999999u64, "by": "model", "label": "x"}).to_string()).unwrap();
        assert!(input_allowed(&ctx, "x").is_err(), "only the person releases");
        grant(10, "Penelope");
        assert_eq!(revoke(), "the release is taken back");
        assert!(input_allowed(&ctx, "x").is_err());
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
}
