//! The state of ScreenCodec in one place: how `screencodec.desktop` and `screencodec.desktop_input` are read, what the
//! model is told about the screen, and the text of every refusal.
//!
//! One parser reads both settings, so the capture, the claude backend, the settings state and `penelope doctor` agree.
//! A value is `off`, `ask` or `on`; `true` and `false` count as `on` and `off`; a missing value means the default; any
//! other value also means the default, and `problems` reports it.
//!
//! Defaults: reading the desktop is `ask` (a capture of the real screen asks the person; pages and pictures need no
//! setting), acting on the desktop is `off` until the person releases the cursor. An agent on its own virtual display
//! needs neither. Purchases and transfers stay refused for agents in `screen::confirm_gate_in`.

use crate::config::Ctx;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Off,
    Ask,
    On,
}

impl Setting {
    pub fn word(self) -> &'static str {
        match self {
            Setting::Off => "off",
            Setting::Ask => "ask",
            Setting::On => "on",
        }
    }
}

/// `Ok(None)` for a missing value, `Err(text)` for a value that is none of the words.
pub fn parse(v: &Value) -> Result<Option<Setting>, String> {
    match v {
        Value::Null => Ok(None),
        Value::Bool(true) => Ok(Some(Setting::On)),
        Value::Bool(false) => Ok(Some(Setting::Off)),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "" => Ok(None),
            "off" | "no" | "false" | "0" => Ok(Some(Setting::Off)),
            "ask" | "confirm" | "fragen" => Ok(Some(Setting::Ask)),
            "on" | "yes" | "true" | "1" => Ok(Some(Setting::On)),
            other => Err(format!("{:?} is not off, ask or on", other)),
        },
        other => Err(format!("{} is not off, ask or on", other)),
    }
}

/// The capture of the real desktop. Default `ask`.
pub fn desktop(ctx: &Ctx) -> Setting {
    parse(&ctx.cfg["screencodec"]["desktop"]).ok().flatten().unwrap_or(Setting::Ask)
}

/// Clicks and typing on the real desktop. Default `off`.
pub fn desktop_input(ctx: &Ctx) -> Setting {
    parse(&ctx.cfg["screencodec"]["desktop_input"]).ok().flatten().unwrap_or(Setting::Off)
}

/// One text per setting that holds a value Penelope cannot read. Empty when all is well.
pub fn problems(ctx: &Ctx) -> Vec<String> {
    let mut out = Vec::new();
    for (key, default) in [("desktop", "ask"), ("desktop_input", "off")] {
        if let Err(e) = parse(&ctx.cfg["screencodec"][key]) {
            out.push(format!("screencodec.{}: {}; Penelope uses the default {}. Set off, ask or on.", key, e, default));
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Available,
    /// `permissions.computer` is ask: every first use asks the person.
    AsksFirst,
    Denied,
    NotInMode { mode: String, has: Vec<String> },
    NotInstalled,
}

/// The modes whose tool list holds the tool.
pub fn modes_with(ctx: &Ctx, tool: &str) -> Vec<String> {
    crate::modes::NAMES.iter().filter(|m| crate::modes::tool_list(ctx, m).contains(&tool)).map(|m| m.to_string()).collect()
}

pub fn installed(ctx: &Ctx) -> bool {
    crate::screen::command_exists(ctx)
}

pub fn state(ctx: &Ctx) -> State {
    if crate::permissions::level_for(ctx, "screen", &Value::Null) == crate::permissions::Level::Deny {
        return State::Denied;
    }
    if !crate::modes::allows(ctx, "screen") {
        return State::NotInMode { mode: crate::modes::current(ctx).unwrap_or_default(), has: modes_with(ctx, "screen") };
    }
    if !installed(ctx) {
        return State::NotInstalled;
    }
    if crate::permissions::level(ctx, "screen") == crate::permissions::Level::Ask {
        return State::AsksFirst;
    }
    State::Available
}

const WHEN: &str = "Read text files with read, web pages with web_search and fetch first. Use screen for pages that need JavaScript or a login, \
for desktop programs and for a visual check of UI work, with level lean or compact first and full only when needed.";

/// The one line the system prompt holds about the screen. It depends only on the settings, never on the grants of the
/// moment, so it stays the same within a session and the prompt cache holds.
pub fn line(ctx: &Ctx) -> String {
    let desk = match desktop(ctx) {
        Setting::Off => "The desktop capture is off in the settings.",
        Setting::Ask => "A capture of the desktop asks the person first.",
        Setting::On => "The desktop capture is on.",
    };
    match state(ctx) {
        State::Available => format!("6. Screen: available. {} {}", WHEN, desk),
        State::AsksFirst => format!("6. Screen: asks the person first (permissions.computer is ask); a refusal is final for that call. {} {}", WHEN, desk),
        State::Denied => "6. Screen: off because permissions.computer is deny. Do not call screen or cursor. If the task needs a look at a page, a picture or the desktop, say so and name permissions.computer.".to_string(),
        State::NotInMode { mode, has } => format!(
            "6. Screen: not in mode {}; modes with it: {}. Do not call screen or cursor; hand_off to such a mode if the task needs a look at a page, a picture or the desktop.",
            if mode.is_empty() { "this".to_string() } else { mode }, if has.is_empty() { "none".to_string() } else { has.join(", ") }),
        State::NotInstalled => "6. Screen: not installed (no screencodec-mcp). Do not call screen. Use read, web_search and fetch, and say so if the task needs a visual check.".to_string(),
    }
}

/// The refusals. Each one names the cause, what the person sets, and what the model does instead.
pub fn desktop_off() -> String {
    "NOT done. Reading the desktop is off (screencodec.desktop is off). Person: set \"screencodec\": {\"desktop\": \"ask\"} in config.json or in the desktop settings. \
Instead: look at a page with screen open, a picture file with screen image, or ask the person to attach a screenshot.".to_string()
}

pub fn not_installed() -> String {
    "NOT done. ScreenCodec is not installed (no screencodec-mcp on the PATH, screencodec.command is empty). Person: install ScreenCodec or set screencodec.command in config.json. \
Instead: read files with read and pages with fetch, and tell the person that a visual check is missing.".to_string()
}

pub fn input_off(what: &str) -> String {
    format!("NOT done. {} needs input on the person's desktop, and screencodec.desktop_input is off. Person: set \"screencodec\": {{\"desktop_input\": \"ask\"}} in config.json or in the desktop settings, \
then release the cursor (/screen grant, or the button in the desktop app). Instead: describe the click to the person, or work on a page with screen open, which needs no release.", what)
}

pub fn not_released(what: &str) -> String {
    format!("NOT done. {} needs the cursor, and the person has not released it. Person: release the cursor (button in the desktop app, or /screen grant in the terminal interface). \
Do not retry in this turn. Instead: read with screen snapshot, or tell the person which element to click.", what)
}

pub fn cursor_off() -> String {
    "NOT moved. The cursor is off (cursor.enabled is false). Person: set \"cursor\": {\"enabled\": true} in config.json. Instead: name the element to click and let the person do it.".to_string()
}

pub fn blank(action: &str) -> String {
    format!("screen {} came back empty. Nothing is shown there or the page did not load. Try screen snapshot with level full once, or say that you could not see it.", action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx_with(cfg: Value) -> Ctx {
        let dir = std::env::temp_dir().join(format!("penelope-screenstate-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)));
        let _ = std::fs::create_dir_all(&dir);
        let mut ctx = crate::config::Ctx { root: dir, cfg: json!({}) };
        ctx.cfg = cfg;
        ctx
    }

    #[test]
    fn one_parser_reads_words_booleans_and_junk() {
        assert_eq!(parse(&json!("off")).unwrap(), Some(Setting::Off));
        assert_eq!(parse(&json!(" ASK ")).unwrap(), Some(Setting::Ask));
        assert_eq!(parse(&json!(true)).unwrap(), Some(Setting::On));
        assert_eq!(parse(&json!(false)).unwrap(), Some(Setting::Off));
        assert_eq!(parse(&json!("none")).unwrap_err().contains("none"), true);
        assert_eq!(parse(&Value::Null).unwrap(), None);
        let ctx = ctx_with(json!({"screencodec": {"desktop": "none", "desktop_input": 7}}));
        assert_eq!((desktop(&ctx), desktop_input(&ctx)), (Setting::Ask, Setting::Off), "junk means the default");
        assert_eq!(problems(&ctx).len(), 2);
        assert_eq!(desktop(&ctx_with(json!({}))), Setting::Ask);
        assert_eq!(desktop_input(&ctx_with(json!({"screencodec": {"desktop_input": true}}))), Setting::On);
    }

    #[test]
    fn the_prompt_line_tells_the_true_state() {
        let _state = crate::cursor::test_state("screenline");
        let fake = std::env::temp_dir().join(format!("penelope-sc-line-{}", std::process::id()));
        std::fs::write(&fake, "x").unwrap();
        let installed = |extra: Value| {
            let mut cfg = json!({"screencodec": {"command": fake.display().to_string()}});
            for (k, v) in extra.as_object().unwrap() { cfg[k] = v.clone(); }
            ctx_with(cfg)
        };
        assert!(line(&installed(json!({}))).contains("available"));
        assert!(line(&installed(json!({"permissions": {"computer": "ask"}}))).contains("asks the person first"));
        assert!(line(&installed(json!({"permissions": {"computer": "deny"}}))).contains("permissions.computer is deny"));
        let chat = line(&installed(json!({"_mode": "chat"})));
        assert!(chat.contains("not in mode chat") && chat.contains("work") && chat.contains("code"), "{}", chat);
        assert!(line(&ctx_with(json!({"screencodec": {"command": "/nonexistent/sc"}}))).contains("not installed"));
        // the line does not change with a grant of the moment
        let a = line(&installed(json!({})));
        crate::cursor::grant(5, "x");
        assert_eq!(a, line(&installed(json!({}))));
        crate::cursor::revoke();
    }

    /// The table: mode x permissions.computer x desktop x desktop_input -> visible tool, result of a desktop capture and
    /// the line the model reads. No ScreenCodec exists in this table, so a call that passes every gate ends on "not installed".
    #[test]
    fn the_table_of_mode_permission_and_settings_gives_one_tool_one_result_and_one_text() {
        let _state = crate::cursor::test_state("screentable");
        let mut rows = 0;
        for mode in ["chat", "agents", "work", "code"] {
            for computer in ["allow", "ask", "deny"] {
                for desk in ["off", "ask", "on"] {
                    for input in ["off", "ask", "on"] {
                        let ctx = ctx_with(json!({"_mode": mode, "permissions": {"computer": computer},
                                                  "screencodec": {"command": "/nonexistent/screencodec-mcp", "desktop": desk, "desktop_input": input}}));
                        let has_tool = matches!(mode, "work" | "code");
                        let visible = crate::modes::allows(&ctx, "screen");
                        let said = crate::route::dispatch(&ctx, "screen", &json!({"action": "desktop"}));
                        let text = said.clone().unwrap_or_else(|e| e);
                        let label = format!("{} {} desktop={} input={}: visible={} -> {}", mode, computer, desk, input, visible, text);
                        let line = line(&ctx);
                        if computer == "deny" {
                            assert!(!visible, "{}", label);
                            assert!(text.contains("switched off") && text.contains("penelope permissions computer"), "{}", label);
                            assert!(line.contains("permissions.computer is deny") && line.contains("Do not call"), "{}", line);
                        } else if !has_tool {
                            assert!(!visible, "{}", label);
                            assert!(text.contains(&format!("Mode {} has no tool screen", mode)) && text.contains("Modes with it: work, code"), "{}", label);
                            assert!(line.contains(&format!("not in mode {}", mode)) && line.contains("work, code"), "{}", line);
                        } else {
                            assert!(visible, "{}", label);
                            if computer == "ask" {
                                assert!(text.contains("needs a yes") && text.contains("permissions.computer"), "{}", label);
                                assert!(line.contains("not installed"), "the line says not installed before it says asks: {}", line);
                            } else if desk == "off" {
                                assert!(text.contains("screencodec.desktop is off") && text.contains("screen open"), "{}", label);
                            } else if input != "off" {
                                assert!(text.contains("has not released it") && text.contains("/screen grant"), "{}", label);
                            } else {
                                assert!(text.contains("could not start") && text.contains("Instead:"), "{}", label);
                            }
                            assert!(line.contains("not installed"), "{}", line);
                        }
                        rows += 1;
                    }
                }
            }
        }
        assert_eq!(rows, 108);
    }

    #[test]
    fn an_installed_screen_reads_available_or_asks_first() {
        let _state = crate::cursor::test_state("screeninstalled");
        let fake = std::env::temp_dir().join(format!("penelope-sc-inst-{}", std::process::id()));
        std::fs::write(&fake, "x").unwrap();
        for (computer, word) in [("allow", "Screen: available"), ("ask", "Screen: asks the person first")] {
            let ctx = ctx_with(json!({"_mode": "work", "permissions": {"computer": computer}, "screencodec": {"command": fake.display().to_string(), "desktop": "ask"}}));
            let l = line(&ctx);
            assert!(l.contains(word) && l.contains("A capture of the desktop asks the person first") && l.contains("lean or compact"), "{}", l);
        }
    }
}
