//! Mods: a folder under `.penelope/mods/NAME/` with a manifest that changes the theme, the picture, the layout and
//! some keys of the interface. One mod is active at a time. The registry `.penelope/mods.json` keeps its name, so the
//! next start comes back with the same look. `/mod off` restores the theme, picture, layout and keys from before.
//!
//! A manifest is `.penelope-mod.json` or `mod.json`:
//! `{"name": "paper", "version": "1.0.0", "description": "...", "theme": {"ink": "#15131C"},
//!   "picture": "picture.png", "layout": "side|top|compact", "keys": {"sidebar": "ctrl+b"}, "startup": "...",
//!   "ui": {"hide": ["tabs"], "labels": {"home.logo": "Ithaka"}, "order": {"sidebar": ["panel.tokens"]}, "density": "compact",
//!   "tokens": {"accent": "#E8825A"}, "css": "desktop.css", "panels": [{"id": "p1", "title": "Viewer", "app": "viewer", "place": "side"}]}}`
//! The interface reads the settings through `Mod`; the picture is loaded by `tui::picture` when the mod goes on.

use crate::config::Ctx;
use crate::theme::Rgb;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const MANIFEST: &str = ".penelope-mod.json";
pub const ALT_MANIFEST: &str = "mod.json";
const MAX_MANIFEST: u64 = 512 * 1024;

/// The actions of the interface a mod may put on another key.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Action {
    Sidebar,
    Palette,
    Providers,
    NewSession,
    Sessions,
    Help,
    TabPrev,
    TabNext,
    CopyLast,
}

impl Action {
    pub const ALL: [Action; 9] = [Action::Sidebar, Action::Palette, Action::Providers, Action::NewSession,
                                  Action::Sessions, Action::Help, Action::TabPrev, Action::TabNext, Action::CopyLast];

    pub fn name(self) -> &'static str {
        match self {
            Action::Sidebar => "sidebar",
            Action::Palette => "palette",
            Action::Providers => "providers",
            Action::NewSession => "new_session",
            Action::Sessions => "sessions",
            Action::Help => "help",
            Action::TabPrev => "tab_prev",
            Action::TabNext => "tab_next",
            Action::CopyLast => "copy_last",
        }
    }

    pub fn parse(name: &str) -> Option<Action> {
        Action::ALL.into_iter().find(|a| a.name() == name.trim().to_lowercase())
    }

    pub fn defaults(self) -> &'static [&'static str] {
        match self {
            Action::Sidebar => &["ctrl+b"],
            Action::Palette => &["ctrl+p"],
            Action::Providers => &["ctrl+o"],
            Action::NewSession => &["ctrl+n"],
            Action::Sessions => &["f2"],
            Action::Help => &["f1"],
            Action::TabPrev => &["f3", "alt+left"],
            Action::TabNext => &["f4", "alt+right"],
            Action::CopyLast => &[],
        }
    }
}

/// The safe subset of a layout: the side panel on the right, no side panel, or a narrower side panel.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Layout {
    #[default]
    Side,
    Top,
    Compact,
}

impl Layout {
    pub fn name(self) -> &'static str {
        match self { Layout::Side => "side", Layout::Top => "top", Layout::Compact => "compact" }
    }

    pub fn parse(name: &str) -> Option<Layout> {
        match name.trim().to_ascii_lowercase().as_str() {
            "side" => Some(Layout::Side),
            "top" => Some(Layout::Top),
            "compact" => Some(Layout::Compact),
            _ => None,
        }
    }

    pub fn shows_sidebar(self) -> bool {
        self != Layout::Top
    }

    pub fn sidebar_width(self) -> u16 {
        match self { Layout::Side => 36, Layout::Compact => 28, Layout::Top => 0 }
    }
}

/// One manifest, ready to be applied. A missing picture is a warning, not a broken mod: the default picture stays.
#[derive(Clone, Debug)]
pub struct Mod {
    pub folder: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub theme: Vec<(String, Rgb)>,
    /// The resolved path, even when the file is missing.
    pub picture: Option<PathBuf>,
    pub picture_label: String,
    pub layout: Layout,
    pub keys: Vec<(Action, String)>,
    pub startup: String,
    /// The checked `ui` block: hidden components, labels, order, density, tokens, css and panels.
    pub ui: Ui,
    /// The code file of a function mod (`modhost`); None for a mod that only changes the look.
    pub main: Option<String>,
    pub permissions: Vec<String>,
    pub icons: Vec<(String, String)>,
    pub warnings: Vec<String>,
}

/// The key bindings of the interface. Defaults come from `Action::defaults`; a mod may replace one action with one key.
#[derive(Clone, Debug, PartialEq)]
pub struct Keys {
    bindings: Vec<(Action, Vec<String>)>,
    custom: Vec<(Action, String)>,
}

impl Default for Keys {
    fn default() -> Keys {
        Keys {
            bindings: Action::ALL.into_iter().map(|a| (a, a.defaults().iter().map(|k| k.to_string()).collect())).collect(),
            custom: Vec::new(),
        }
    }
}

impl Keys {
    /// The default keys with the bindings of a mod laid over them. A collision is refused with both action names.
    pub fn with(&self, overrides: &[(Action, String)]) -> Result<Keys, String> {
        let mut bindings = self.bindings.clone();
        for (action, key) in overrides {
            if let Some(slot) = bindings.iter_mut().find(|(a, _)| a == action) {
                slot.1 = vec![key.clone()];
            }
        }
        let mut seen: Vec<(String, Action)> = Vec::new();
        for (action, keys) in &bindings {
            for key in keys {
                if let Some((_, other)) = seen.iter().find(|(k, _)| k == key) {
                    return Err(format!("the key {} is bound to {} and {}", key, other.name(), action.name()));
                }
                seen.push((key.clone(), *action));
            }
        }
        Ok(Keys { bindings, custom: overrides.to_vec() })
    }

    pub fn action_for(&self, key: &str) -> Option<Action> {
        self.bindings.iter().find(|(_, keys)| keys.iter().any(|k| k == key)).map(|(a, _)| *a)
    }

    /// A default key of an action the mod moved: it must do nothing instead of its old job.
    pub fn is_displaced_default(&self, key: &str) -> bool {
        self.custom.iter().any(|(action, _)| action.defaults().contains(&key) && self.action_for(key).is_none())
    }

    /// The first key of one action, for tests and the mod report.
    #[cfg(test)]
    pub fn binding(&self, action: Action) -> String {
        self.bindings.iter().find(|(a, _)| *a == action).and_then(|(_, keys)| keys.first().cloned()).unwrap_or_default()
    }
}

pub fn mods_dir(ctx: &Ctx) -> PathBuf {
    ctx.root.join("mods")
}

pub fn registry(ctx: &Ctx) -> PathBuf {
    ctx.root.join("mods.json")
}

fn read_registry(ctx: &Ctx) -> Value {
    fs::read_to_string(registry(ctx)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({"active": null}))
}

/// The folder name of the active mod.
pub fn active(ctx: &Ctx) -> Option<String> {
    read_registry(ctx)["active"].as_str().map(str::to_string).filter(|s| !s.is_empty())
}

/// Remembers the active mod, or forgets it with None.
pub fn set_active(ctx: &Ctx, name: Option<&str>) -> Result<(), String> {
    // a mod with code is switched on only by the yes of the person in Penelope Desktop (`modhost::enable`)
    if name.is_some_and(|n| open(ctx, n).is_ok_and(|m| m.main.is_some())) {
        return Err("this mod has code. Switch it on in Penelope Desktop under Einstellungen > Mods, which shows its rights".to_string());
    }
    let mut value = read_registry(ctx);
    if !value.is_object() {
        value = json!({});
    }
    value["active"] = match name {
        Some(name) => json!(name),
        None => Value::Null,
    };
    if let Some(obj) = value.as_object_mut() {
        obj.entry("version").or_insert(json!(1));
    }
    fs::create_dir_all(ctx.root.as_path()).map_err(|e| format!("the mods registry cannot be written: {}", e))?;
    fs::write(registry(ctx), serde_json::to_string_pretty(&value).unwrap())
        .map_err(|e| format!("the mods registry cannot be written: {}", e))
}

/// True for a folder name that stays inside `.penelope/mods`.
fn valid_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty() && name.len() <= 64 && !name.starts_with('.') && name != "." && name != ".."
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Opens one mod and checks all of it. Nothing is applied here: a broken manifest must leave the old look untouched.
pub fn open(ctx: &Ctx, folder: &str) -> Result<Mod, String> {
    let folder = folder.trim();
    if !valid_name(folder) {
        return Err(format!("\"{}\" is not a mod name (letters, digits, - _ and . only)", folder));
    }
    let dir = mods_dir(ctx).join(folder);
    if !dir.is_dir() {
        return Err(format!("there is no mod folder at {}", crate::files::show(&dir)));
    }
    let file = [MANIFEST, ALT_MANIFEST].iter().map(|name| dir.join(name)).find(|p| p.is_file())
        .ok_or_else(|| format!("no {} or {} in {}", MANIFEST, ALT_MANIFEST, crate::files::show(&dir)))?;
    let size = fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
    if size > MAX_MANIFEST {
        return Err(format!("{} is larger than 512 KB", crate::files::show(&file)));
    }
    let text = fs::read_to_string(&file).map_err(|e| format!("{} cannot be read: {}", crate::files::show(&file), e))?;
    parse(folder, &dir, &text)
}

/// Reads a manifest. `dir` is the folder of the mod, for a relative picture path.
pub fn parse(folder: &str, dir: &Path, text: &str) -> Result<Mod, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("the manifest is not valid JSON: {}", e))?;
    let object = value.as_object().ok_or("the manifest must be a JSON object")?;
    let text_field = |key: &str| -> Result<Option<String>, String> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
            Some(_) => Err(format!("{} must be text", key)),
        }
    };
    let name = text_field("name")?.filter(|n| !n.is_empty()).ok_or("the manifest has no name")?;
    let version = text_field("version")?.unwrap_or_default();
    let description = text_field("description")?.unwrap_or_default();
    let startup = text_field("startup")?.unwrap_or_default();

    let mut theme = Vec::new();
    match object.get("theme") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (key, value) in map {
                if !crate::theme::NAMES.contains(&key.as_str()) {
                    return Err(format!("theme colour \"{}\" is not one of {}", key, crate::theme::NAMES.join(", ")));
                }
                let raw = value.as_str().ok_or_else(|| format!("theme.{} must be a hex colour such as #E8825A", key))?;
                let rgb = parse_hex(raw).ok_or_else(|| format!("theme.{} = {} is not a hex colour such as #E8825A", key, raw))?;
                theme.push((key.clone(), rgb));
            }
        }
        Some(_) => return Err("theme must be an object of colour names".to_string()),
    }

    let layout = match text_field("layout")?.filter(|l| !l.is_empty()) {
        Some(layout) => Layout::parse(&layout).ok_or_else(|| format!("layout {} is not side, top or compact", layout))?,
        None => Layout::Side,
    };

    let mut keys = Vec::new();
    match object.get("keys") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (action, value) in map {
                let action = Action::parse(action)
                    .ok_or_else(|| format!("key action \"{}\" is not one of {}", action, action_names()))?;
                let raw = value.as_str().ok_or_else(|| format!("keys.{} must be a key such as ctrl+b", action.name()))?;
                keys.push((action, normalize_key(raw)?));
            }
            Keys::default().with(&keys)?;
        }
        Some(_) => return Err("keys must be an object from action to key".to_string()),
    }

    let picture_label = text_field("picture")?.unwrap_or_default();
    let mut warnings = Vec::new();
    let picture = if picture_label.is_empty() {
        None
    } else {
        let extension = Path::new(&picture_label).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if !matches!(extension.as_str(), "png" | "jpg" | "jpeg") {
            return Err(format!("picture {} is not a .png, .jpg or .jpeg file", picture_label));
        }
        let path = if Path::new(&picture_label).is_absolute() { PathBuf::from(&picture_label) } else { dir.join(&picture_label) };
        if !path.is_file() {
            warnings.push(format!("the picture {} is missing; the default picture stays", picture_label));
        }
        Some(path)
    };

    let extras = crate::modhost::parse_extras(dir, object)?;
    let ui = parse_ui(dir, object.get("ui").unwrap_or(&Value::Null), &mut warnings)?;

    Ok(Mod { folder: folder.to_string(), name, version, description, theme, picture, picture_label,
             layout, keys, startup, ui, main: extras.main, permissions: extras.permissions, icons: extras.icons, warnings })
}

fn action_names() -> String {
    Action::ALL.iter().map(|a| a.name()).collect::<Vec<_>>().join(", ")
}

/// `#RRGGBB` or `RRGGBB` to a colour.
pub fn parse_hex(raw: &str) -> Option<Rgb> {
    let text = raw.trim().trim_start_matches('#');
    if text.len() != 6 || !text.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&text[i..i + 2], 16).ok();
    Some((byte(0)?, byte(2)?, byte(4)?))
}

/// A key a mod may bind: ctrl+ or alt+ with a letter or digit, or F1 to F12. The fixed keys stay fixed.
pub fn normalize_key(raw: &str) -> Result<String, String> {
    let lower = raw.trim().to_ascii_lowercase().replace(' ', "");
    if lower.is_empty() {
        return Err("a key cannot be empty".to_string());
    }
    if matches!(lower.as_str(), "esc" | "ctrl+c" | "f5" | "f6") || lower.ends_with("+f5") || lower.ends_with("+f6") {
        return Err(format!("{} cannot be changed by a mod", lower));
    }
    let parts: Vec<&str> = lower.split('+').collect();
    let (base, mods) = parts.split_last().ok_or("a key cannot be empty")?;
    let mut ctrl = false;
    let mut alt = false;
    for modifier in mods {
        match *modifier {
            "ctrl" if !ctrl => ctrl = true,
            "alt" if !alt => alt = true,
            "ctrl" | "alt" => return Err(format!("{} names a modifier twice", lower)),
            other => return Err(format!("{} uses {}, but only ctrl+ and alt+ are allowed", lower, other)),
        }
    }
    let function = base.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()).filter(|n| (1..=12).contains(n)).is_some();
    let plain = base.len() == 1 && base.chars().all(|c| c.is_ascii_alphanumeric());
    if !function && !plain {
        return Err(format!("{} is not a letter, a digit or f1 to f12", base));
    }
    if mods.is_empty() && !function {
        return Err(format!("{} is a plain key and would be typed into the input; add ctrl+ or alt+", base));
    }
    let mut out = String::new();
    if ctrl { out.push_str("ctrl+"); }
    if alt { out.push_str("alt+"); }
    out.push_str(base);
    Ok(out)
}

/// One row of `/mod list`.
#[derive(Clone, Debug)]
pub struct Listing {
    pub folder: String,
    pub module: Option<Mod>,
    pub error: Option<String>,
}

/// Every folder under `.penelope/mods`, with the manifest read or the reason it was refused.
pub fn list(ctx: &Ctx) -> Vec<Listing> {
    let dir = mods_dir(ctx);
    let mut out = Vec::new();
    let Ok(read) = fs::read_dir(&dir) else { return out };
    let mut entries: Vec<_> = read.flatten().filter(|e| e.path().is_dir()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let folder = entry.file_name().to_string_lossy().to_string();
        match open(ctx, &folder) {
            Ok(module) => out.push(Listing { folder, module: Some(module), error: None }),
            Err(error) => out.push(Listing { folder, module: None, error: Some(error) }),
        }
    }
    out
}

/// The text behind `/mod list`.
pub fn report(ctx: &Ctx) -> String {
    let mut out = format!("Mods under {}\n\n", crate::files::show(&mods_dir(ctx)));
    let active = active(ctx);
    let list = list(ctx);
    if list.is_empty() {
        out.push_str("No mod yet. /mod new \"what it should change\" lets the model write one.\n");
    }
    for entry in &list {
        let is_active = active.as_deref() == Some(entry.folder.as_str());
        match &entry.module {
            Some(m) => {
                if m.main.is_some() {
                    out.push_str(&format!("◆ {} · {} · code · rights: {} · switched on in Penelope Desktop\n", entry.folder, m.name,
                                          if m.permissions.is_empty() { "none".to_string() } else { m.permissions.join(", ") }));
                    if !m.description.is_empty() {
                        out.push_str(&format!("    {}\n", m.description));
                    }
                    continue;
                }
                out.push_str(&format!("{} {} · {} · {}{}\n", if is_active { "●" } else { "○" }, entry.folder, m.name,
                                      if m.version.is_empty() { "no version".to_string() } else { format!("version {}", m.version) },
                                      if is_active { " · active" } else { "" }));
                if !m.description.is_empty() {
                    out.push_str(&format!("    {}\n", m.description));
                }
                out.push_str(&format!("    {} · {} colour{} · picture {} · {} key{}\n", m.layout.name(), m.theme.len(),
                                      if m.theme.len() == 1 { "" } else { "s" },
                                      if m.picture_label.is_empty() { "default".to_string() } else { m.picture_label.clone() },
                                      m.keys.len(), if m.keys.len() == 1 { "" } else { "s" }));
                if !m.ui.is_empty() {
                    out.push_str(&format!("    ui: {}\n", m.ui.summary()));
                }
                for warning in &m.warnings {
                    out.push_str(&format!("    ! {}\n", warning));
                }
            }
            None => out.push_str(&format!("✖ {} · refused: {}\n", entry.folder, entry.error.as_deref().unwrap_or("unknown error"))),
        }
    }
    out.push_str("\n/mod on NAME applies one mod; only one is active at a time.\n/mod off restores the theme, picture, layout, keys and ui from before.\n/mod show prints the ui block of the active mod; /mod components lists the ids a ui block can use.\n");
    out
}

/// Deletes the folder of a mod. The command turns an active mod off first.
pub fn remove(ctx: &Ctx, folder: &str) -> Result<String, String> {
    let folder = folder.trim();
    if !valid_name(folder) {
        return Err(format!("\"{}\" is not a mod name", folder));
    }
    let dir = mods_dir(ctx).join(folder);
    if !dir.is_dir() {
        return Err(format!("there is no mod named {}", folder));
    }
    fs::remove_dir_all(&dir).map_err(|e| format!("{} cannot be removed: {}", crate::files::show(&dir), e))?;
    if active(ctx).as_deref() == Some(folder) {
        set_active(ctx, None)?;
    }
    Ok(format!("mod {} removed; {} is gone", folder, crate::files::show(&dir)))
}

fn suggest_name(request: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in request.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
        if out.len() >= 32 {
            break;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() { "custom".to_string() } else { out }
}

fn available_name(ctx: &Ctx, base: &str) -> String {
    let dir = mods_dir(ctx);
    if !dir.join(base).exists() {
        return base.to_string();
    }
    for n in 2..100 {
        let name = format!("{}-{}", base, n);
        if !dir.join(&name).exists() {
            return name;
        }
    }
    format!("{}-{}", base, std::process::id())
}

/// The prompt for `/mod new`: the model writes the manifest and the picture with its normal tools, no special crate.
/// Returns the folder name and the text of the turn.
pub fn new_request(ctx: &Ctx, request: &str) -> (String, String) {
    let request = request.trim();
    let name = available_name(ctx, &suggest_name(request));
    let dir = mods_dir(ctx).join(&name);
    let _ = fs::create_dir_all(&dir);
    let colors = crate::theme::NAMES.join(", ");
    let actions = action_names();
    let prompt = format!(
        "Write a Penelope mod for this request: \"{request}\"\n\n\
A mod is one folder with a manifest. Create this folder: {dir}\n\
Write the manifest as {manifest} (or {alt}) with the normal write tool. Use run only to copy a picture.\n\n\
Fields of the manifest:\n\
- name: \"{name}\" (required, text)\n\
- version: \"1.0.0\"\n\
- description: one short line\n\
- theme: optional object; the only keys are {colors}; each value is #RRGGBB\n\
- picture: optional path inside the mod folder to a .png, .jpg or .jpeg; copy the picture the person named into the folder first\n\
- layout: \"side\", \"top\" or \"compact\" (side keeps the right panel, top hides it, compact narrows it)\n\
- keys: optional object from action to key; the actions are {actions}; keys look like ctrl+b, alt+1 or f7. esc, ctrl+c, f5 and f6 cannot be changed\n\
- startup: optional line Penelope shows when the mod goes on\n\
- ui: optional object that changes single components. Fields: hide (list of component ids), labels (object from id to a text of at most 80 characters), \
order (object with sidebar: list of panel.* ids), density (\"comfortable\" or \"compact\"), tokens (names {tokens}; colours #RRGGBB, sizes 8px or 0.9rem, fonts as plain family names), \
css (a .css file in the mod folder, at most 64 KB, no @import, no url( except data:image/), panels (list of objects with id, title, app and place side or bottom). \
The component ids are: {components}. composer cannot be hidden\n\
- main: only when the mod has to do something (react to events, add a button, a slash command or a panel): a .js file in the folder, with permissions (a list of events, read:messages, ui, panels, commands, composer, storage; only those it uses). Such a mod has no theme, layout, keys, picture or ui beside ui.icons. Its only object is penelope: on(event, fn) (answer_start, answer_end {{ok, ms, tokens_in, tokens_out, eur}}, tool_end {{name, ok}}, message_sent, click), ui.set(\"status\"|\"header\"|\"sidebar\"|\"composer\"|\"message\"|\"panel\", item), ui.toast(text), commands.register(name, description, fn), storage.get/set, composer.insert(text). No DOM, no network. The person switches it on in Penelope Desktop\n\n\
Rules: do not edit config.json; keep the manifest valid JSON; every colour and action name must be from those lists; no key may be bound twice. If the person named a picture, copy that file into {dir} and name it in picture. After writing, say which files you wrote. /mod on {name} applies the mod.",
        request = request, dir = dir.display(), manifest = MANIFEST, alt = ALT_MANIFEST, name = name,
        colors = colors, actions = actions, tokens = TOKEN_NAMES.join(", "),
        components = COMPONENTS.iter().map(|c| format!("{} ({})", c.id, c.surface)).collect::<Vec<_>>().join(", "));
    (name, prompt)
}

// ---------------------------------------------------------------------------------------------------------------
// The ui block: components, labels, density, tokens, css and panels
// ---------------------------------------------------------------------------------------------------------------

/// One part of an interface that a mod may hide, rename or order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Component {
    pub id: &'static str,
    /// "cli", "desktop" or "both".
    pub surface: &'static str,
    pub what: &'static str,
}

const fn comp(id: &'static str, surface: &'static str, what: &'static str) -> Component {
    Component { id, surface, what }
}

/// The components of the terminal UI (`cli/src/tui/view.rs`) and of Penelope Desktop (`ui/index.html`). A front end
/// ignores the ids of the other surface.
static COMPONENTS: &[Component] = &[
    comp("tabs", "cli", "the row of session tabs above the chat"),
    comp("footer", "cli", "the bottom row with the folder, the model and the version"),
    comp("home.logo", "cli", "the name PENELOPE on the start screen; a label replaces the name"),
    comp("home.tagline", "cli", "the line under the name on the start screen; a label replaces it"),
    comp("home.stats", "cli", "the list of waypoints, walks, ScreenCodec and plugins beside the picture on the start screen"),
    comp("picture", "cli", "the painted picture on the start screen and in the side panel"),
    comp("sidebar", "cli", "the whole side panel"),
    comp("sidebar.header", "cli", "the Penelope name and mood at the top of the side panel; a label replaces the name"),
    comp("panel.subagents", "cli", "side panel section: the crew and the last scout, agent and hand_off calls with state and model"),
    comp("panel.clusters", "cli", "side panel section: running clusters with state, parts done of total and cost"),
    comp("panel.sessions", "cli", "side panel section: the last 5 sessions, the current one marked"),
    comp("panel.context", "cli", "side panel section: context tokens used against the limit of the main model"),
    comp("panel.tokens", "cli", "side panel section: tokens in and out, cost of the session and of the last turn, mode"),
    comp("panel.plan", "cli", "side panel section: the steps of the running plan"),
    comp("panel.memory", "cli", "side panel section: the way through the memory map, waypoints, learned notes"),
    comp("panel.routed", "cli", "side panel section: output kept from the main model by the weaker model"),
    comp("panel.plugins", "cli", "side panel section: ScreenCodec, cursor, plugins, clusters and run policy"),
    comp("status", "cli", "the line under the input with toast, spinner and \"esc stops\""),
    comp("hints", "cli", "the key hints at the right end of the line under the input"),
    comp("composer", "both", "the input box; it cannot be hidden, a label replaces its placeholder in the terminal"),
    comp("composer.meta", "cli", "the line inside the input box with the model names; a label replaces the word Penelope"),
    comp("transcript.tool", "both", "the tool cards in the chat"),
    comp("transcript.note", "cli", "the status notes of the harness in the chat"),
    comp("transcript.loom", "cli", "the weaving block that shows while the model works"),
    comp("atmosphere", "desktop", "the moving background orbs"),
    comp("header", "desktop", "the top bar"),
    comp("header.brand", "desktop", "the name Penelope Desktop in the top bar"),
    comp("header.sessions", "desktop", "the button that opens the sessions pane"),
    comp("header.env", "desktop", "the button that opens the side panel"),
    comp("header.model", "desktop", "the model chip in the top bar"),
    comp("header.cost", "desktop", "the run cost in the top bar"),
    comp("header.ask", "desktop", "the Ask button in the top bar"),
    comp("header.settings", "desktop", "the Settings button in the top bar"),
    comp("rail", "desktop", "the navigation column on the left"),
    comp("rail.chat", "desktop", "the Chat entry of the rail"),
    comp("rail.cluster", "desktop", "the Cluster entry of the rail"),
    comp("rail.files", "desktop", "the Files entry of the rail"),
    comp("rail.eval", "desktop", "the Eval entry of the rail"),
    comp("rail.workflows", "desktop", "the Workflows entry of the rail"),
    comp("rail.memory", "desktop", "the Memory entry of the rail"),
    comp("rail.settings", "desktop", "the Settings entry of the rail"),
    comp("rail.status", "desktop", "the project line at the foot of the rail"),
    comp("rail.account", "desktop", "the Account button at the foot of the rail"),
    comp("sessions", "desktop", "the sessions pane next to the rail"),
    comp("chat.head", "desktop", "the title row of the chat with New chat and Sessions"),
    comp("chat.modes", "desktop", "the four modes Chat, Work, Agents, Code"),
    comp("chat.stream", "desktop", "the message list"),
    comp("chat.empty", "desktop", "the empty state of a new chat"),
    comp("chat.asklog", "desktop", "the log of answered questions"),
    comp("composer.model", "desktop", "the model chip under the input"),
    comp("composer.effort", "desktop", "the effort buttons under the input"),
    comp("composer.route", "desktop", "the route chip under the input"),
    comp("composer.hint", "desktop", "the Enter and command hint under the input"),
    comp("side", "desktop", "the whole side panel on the right"),
    comp("side.subagents", "desktop", "running scouts, agents and hand-offs"),
    comp("side.clusters", "desktop", "active and all clusters"),
    comp("side.sessions", "desktop", "the last five sessions"),
    comp("side.context", "desktop", "context against the limit of the main model"),
    comp("side.tokens", "desktop", "tokens and cost of the session and the last turn"),
    comp("side.plan", "desktop", "month and session budget"),
    comp("side.memory", "desktop", "memories"),
    comp("side.routed", "desktop", "escalation of the saving mode"),
    comp("side.plugins", "desktop", "background tasks and servers"),
    comp("side.questions", "desktop", "answered questions"),
    comp("header.inbox", "desktop", "the bell with the count of unread events"),
    comp("header.screen", "desktop", "the pill shown while the screen is in use"),
    comp("inbox", "desktop", "the panel of events under the bell"),
    comp("inbox.list", "desktop", "the list of events"),
    comp("inbox.readall", "desktop", "the button that marks every event read"),
    comp("inbox.clear", "desktop", "the button that clears the events"),
    comp("chat.runs", "desktop", "the run cards in the message list"),
    comp("chat.note", "desktop", "the message notes in the message list"),
    comp("composer.edit", "desktop", "the hint that the last message is being edited"),
    comp("side.runs.agents", "desktop", "run cards and tool calls in the Subagenten section"),
    comp("side.runs.clusters", "desktop", "cluster cards in the Cluster section"),
    comp("sessions.list", "desktop", "the session rows with their actions"),
    comp("sessions.archive", "desktop", "the toggle that shows archived sessions"),
];

/// Components that stay on screen because the person needs them to leave a mod.
const NOT_HIDDEN: &[&str] = &["composer"];

/// The registry of components.
pub fn ui_components() -> &'static [Component] {
    COMPONENTS
}

fn component_ids() -> String {
    COMPONENTS.iter().map(|c| c.id).collect::<Vec<_>>().join(", ")
}

/// The ids `order.sidebar` accepts: the sections of the side panel.
pub fn sidebar_sections() -> Vec<&'static str> {
    COMPONENTS.iter().filter(|c| c.id.starts_with("panel.")).map(|c| c.id).collect()
}

/// The registry as a table, for `/mod components` and `penelope mod components`.
pub fn components_text() -> String {
    let width = COMPONENTS.iter().map(|c| c.id.len()).max().unwrap_or(0);
    let mut out = String::from("Components a mod can hide, rename or order (ui.hide, ui.labels, ui.order.sidebar)\n\n");
    for surface in ["cli", "desktop", "both"] {
        for c in COMPONENTS.iter().filter(|c| c.surface == surface) {
            out.push_str(&format!("{:<w$}  {:<7}  {}\n", c.id, c.surface, c.what, w = width));
        }
    }
    out.push_str("\nui.order.sidebar takes the panel.* ids. composer cannot be hidden.\n");
    out
}

fn components_json() -> Value {
    Value::Array(COMPONENTS.iter().map(|c| json!({"id": c.id, "surface": c.surface, "what": c.what})).collect())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

impl Density {
    pub fn name(self) -> &'static str {
        match self { Density::Comfortable => "comfortable", Density::Compact => "compact" }
    }
}

/// The names `ui.tokens` accepts.
pub const TOKEN_NAMES: &[&str] = &["accent", "bg", "surface", "text", "muted", "line", "radius", "font", "mono_font", "font_size"];

/// An extra panel of Penelope Desktop that shows an installed app. The app is looked up when the mod goes on.
#[derive(Clone, Debug, PartialEq)]
pub struct UiPanel {
    pub id: String,
    pub title: String,
    pub app: String,
    pub place: String,
}

/// The `ui` block of a manifest, checked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ui {
    pub hide: Vec<String>,
    pub labels: Vec<(String, String)>,
    pub order_sidebar: Vec<String>,
    pub density: Density,
    pub tokens: Vec<(String, String)>,
    /// The file name as the manifest wrote it.
    pub css: Option<String>,
    /// The checked text of that file; empty when the file is missing.
    pub css_text: String,
    pub panels: Vec<UiPanel>,
}

impl Ui {
    pub fn hidden(&self, id: &str) -> bool {
        self.hide.iter().any(|h| h == id)
    }

    /// The label of a component, or the default text.
    pub fn label<'a>(&'a self, id: &str, default: &'a str) -> &'a str {
        self.labels.iter().find(|(k, _)| k == id).map(|(_, v)| v.as_str()).unwrap_or(default)
    }

    pub fn compact(&self) -> bool {
        self.density == Density::Compact
    }

    /// True when the block changes nothing.
    pub fn is_empty(&self) -> bool {
        *self == Ui::default()
    }

    pub fn summary(&self) -> String {
        format!("{} hidden · {} label{} · {} · {} token{} · css {} · {} panel{}", self.hide.len(), self.labels.len(),
                if self.labels.len() == 1 { "" } else { "s" }, self.density.name(), self.tokens.len(),
                if self.tokens.len() == 1 { "" } else { "s" }, self.css.clone().unwrap_or_else(|| "none".to_string()),
                self.panels.len(), if self.panels.len() == 1 { "" } else { "s" })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "hide": self.hide,
            "labels": self.labels.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<String, Value>>(),
            "order": {"sidebar": self.order_sidebar},
            "density": self.density.name(),
            "tokens": self.tokens.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<String, Value>>(),
            "css": if self.css.is_some() && !self.css_text.is_empty() { json!(self.css_text) } else { Value::Null },
            "panels": self.panels.iter().map(|p| json!({"id": p.id, "title": p.title, "app": p.app, "place": p.place})).collect::<Vec<_>>(),
        })
    }
}

fn known_id(field: &str, id: &str) -> Result<(), String> {
    if COMPONENTS.iter().any(|c| c.id == id) {
        Ok(())
    } else {
        Err(format!("ui.{}: \"{}\" is not a component. The valid ids are {}", field, id, component_ids()))
    }
}

fn clean_text(what: &str, text: &str, max: usize) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("{} is empty", what));
    }
    if text.chars().count() > max {
        return Err(format!("{} is longer than {} characters", what, max));
    }
    if text.chars().any(|c| c.is_control()) {
        return Err(format!("{} holds a control character", what));
    }
    Ok(text.to_string())
}

fn string_list(field: &str, value: &Value) -> Result<Vec<String>, String> {
    let list = value.as_array().ok_or_else(|| format!("ui.{} must be a list of component ids", field))?;
    list.iter().map(|v| v.as_str().map(|s| s.trim().to_string()).ok_or_else(|| format!("ui.{} must hold only text", field))).collect()
}

fn hex_token(value: &str) -> bool {
    let digits = value.strip_prefix('#').unwrap_or("");
    matches!(digits.len(), 3 | 6 | 8) && digits.chars().all(|c| c.is_ascii_hexdigit())
}

fn size_token(value: &str) -> bool {
    let number = value.strip_suffix("px").or_else(|| value.strip_suffix("rem")).unwrap_or("");
    let mut parts = number.splitn(2, '.');
    let whole = parts.next().unwrap_or("");
    let frac = parts.next();
    !whole.is_empty() && whole.len() <= 3 && whole.chars().all(|c| c.is_ascii_digit())
        && frac.map(|f| !f.is_empty() && f.len() <= 3 && f.chars().all(|c| c.is_ascii_digit())).unwrap_or(true)
}

fn font_token(value: &str) -> bool {
    !value.is_empty() && value.chars().count() <= 120
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | ',' | '"' | '\'' | '-'))
}

fn check_token(name: &str, value: &str) -> Result<(), String> {
    let ok = match name {
        "accent" | "bg" | "surface" | "text" | "muted" | "line" => hex_token(value),
        "radius" | "font_size" => size_token(value),
        "font" | "mono_font" => font_token(value),
        _ => return Err(format!("ui.tokens: \"{}\" is not a token. The tokens are {}", name, TOKEN_NAMES.join(", "))),
    };
    if ok {
        Ok(())
    } else {
        let want = match name {
            "radius" | "font_size" => "a size such as 8px or 0.9rem",
            "font" | "mono_font" => "a font family of letters, digits, spaces, commas, quotes and hyphens",
            _ => "a hex colour such as #E8825A",
        };
        Err(format!("ui.tokens.{} = {} is not {}", name, value, want))
    }
}

/// True if a backslash stands outside a quoted string: CSS escapes could spell a refused word there.
fn escape_outside_strings(css: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut chars = css.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == '\\' {
                    chars.next();
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '\\' => return true,
                _ => {}
            },
        }
    }
    false
}

/// The text of a mod stylesheet is refused when it can load or run anything: `@import`, `url(` that does not point to
/// `data:image/` or to a `#fragment`, `image-set(`, `src(`, `expression(`, `javascript:`, `behavior:`, `-moz-binding`,
/// `<`, and CSS escapes outside strings. It also refuses the property `content`, a selector that names a dialog
/// (`.modal`, `#ask-modal`, `#approval-modal`, `#dialog-modal`, `dialog`, `.opt`, `.perm`) and `!important` on `display`,
/// `visibility`, `opacity` and `pointer-events`.
pub fn check_css(css: &str) -> Result<(), String> {
    let lower = css.to_ascii_lowercase();
    for word in ["@import", "expression(", "javascript:", "behavior:", "-moz-binding", "image-set(", "src(", "<"] {
        if lower.contains(word) {
            return Err(format!("the css holds {}, which a mod may not use", word));
        }
    }
    if escape_outside_strings(css) {
        return Err("the css holds a backslash outside a string; escapes could hide a refused word".to_string());
    }
    let mut rest = lower.as_str();
    while let Some(at) = rest.find("url(") {
        let after = rest[at + 4..].trim_start();
        let after = after.trim_start_matches(['"', '\'']);
        let arg: String = after.chars().take_while(|c| !matches!(c, ')' | '"' | '\'')).collect();
        if arg.contains('\\') || !(arg.starts_with("data:image/") || arg.starts_with('#')) {
            let shown: String = arg.chars().take(40).collect();
            return Err(format!("the css holds url({}...), but url( may only point to data:image/ or a #fragment", shown));
        }
        rest = &rest[at + 4..];
    }
    check_css_rules(css)
}

/// The refused name in a selector, if any: a word with the character before it, so `.modal` is refused and `.modals`
/// is not.
fn dialog_name(selector: &str) -> Option<&'static str> {
    let chars: Vec<char> = selector.to_ascii_lowercase().chars().collect();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut i = 0;
    while i < chars.len() {
        if !word(chars[i]) { i += 1; continue; }
        let start = i;
        while i < chars.len() && word(chars[i]) { i += 1; }
        let ident: String = chars[start..i].iter().collect();
        let before = if start > 0 { chars[start - 1] } else { ' ' };
        match (before, ident.as_str()) {
            (_, "dialog") => return Some("dialog"),
            ('.', "modal") => return Some(".modal"),
            ('.', "opt") => return Some(".opt"),
            ('.', "perm") => return Some(".perm"),
            ('#', "ask-modal") => return Some("#ask-modal"),
            ('#', "studio-modal") => return Some("#studio-modal"),
            ('#', "approval-modal") => return Some("#approval-modal"),
            ('#', "dialog-modal") => return Some("#dialog-modal"),
            _ => {}
        }
    }
    None
}

/// Selectors and properties that could cover or change what the person reads in an approval: no `content`, no
/// selector that names a dialog, and no `!important` on what shows or hides an element.
fn check_css_rules(css: &str) -> Result<(), String> {
    let (mut segments, mut cur, mut chars) = (Vec::<(String, char)>::new(), String::new(), css.chars().peekable());
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() { if prev == '*' && n == '/' { break; } prev = n; }
                cur.push(' ');
            }
            '"' | '\'' => {
                cur.push(c);
                for n in chars.by_ref() { cur.push(n); if n == c { break; } }
            }
            '(' if cur.to_ascii_lowercase().ends_with("url") => {
                cur.push(c);
                for n in chars.by_ref() { cur.push(n); if n == ')' { break; } }
            }
            '{' | '}' | ';' => segments.push((std::mem::take(&mut cur), c)),
            _ => cur.push(c),
        }
    }
    segments.push((cur, ';'));
    for (text, end) in &segments {
        let lower = text.to_ascii_lowercase();
        let lower = lower.trim();
        if *end == '{' {
            if lower.starts_with('@') { continue; }
            for selector in lower.split(',') {
                if let Some(name) = dialog_name(selector) {
                    return Err(format!("the css selector `{}` names {}, and a mod may not style the dialogs where the person approves a call (refused: .modal, #ask-modal, #approval-modal, #dialog-modal, dialog, .opt, .perm)", selector.trim(), name));
                }
            }
        } else if let Some((property, value)) = lower.split_once(':') {
            let property = property.trim();
            if property == "content" {
                return Err("the css sets the property content, and a mod may not use it: it could write text into an approval dialog".to_string());
            }
            let value: String = value.split_whitespace().collect();
            if value.ends_with("!important") && matches!(property, "display" | "visibility" | "opacity" | "pointer-events") {
                return Err(format!("the css sets {} with !important, and a mod may not do that: it could hide or cover a dialog", property));
            }
        }
    }
    Ok(())
}

fn parse_ui(dir: &Path, value: &Value, warnings: &mut Vec<String>) -> Result<Ui, String> {
    let map = match value {
        Value::Null => return Ok(Ui::default()),
        Value::Object(map) => map,
        _ => return Err("ui must be an object".to_string()),
    };
    for key in map.keys() {
        if !["hide", "labels", "order", "density", "tokens", "css", "panels", "icons"].contains(&key.as_str()) {
            return Err(format!("ui.{} is not a field. The fields are hide, labels, order, density, tokens, css, panels, icons", key));
        }
    }
    let mut ui = Ui::default();
    if let Some(v) = map.get("hide").filter(|v| !v.is_null()) {
        for id in string_list("hide", v)? {
            known_id("hide", &id)?;
            if NOT_HIDDEN.contains(&id.as_str()) {
                return Err(format!("ui.hide: {} cannot be hidden, because the person needs it to type", id));
            }
            if !ui.hide.contains(&id) {
                ui.hide.push(id);
            }
        }
    }
    if let Some(v) = map.get("labels").filter(|v| !v.is_null()) {
        let labels = v.as_object().ok_or("ui.labels must be an object from component id to text")?;
        for (id, text) in labels {
            known_id("labels", id)?;
            let text = text.as_str().ok_or_else(|| format!("ui.labels.{} must be text", id))?;
            ui.labels.push((id.clone(), clean_text(&format!("ui.labels.{}", id), text, 80)?));
        }
    }
    if let Some(v) = map.get("order").filter(|v| !v.is_null()) {
        let order = v.as_object().ok_or("ui.order must be an object")?;
        for (key, list) in order {
            if key != "sidebar" {
                return Err(format!("ui.order.{} cannot be ordered. Only sidebar can", key));
            }
            let valid = sidebar_sections();
            for id in string_list("order.sidebar", list)? {
                known_id("order.sidebar", &id)?;
                if !valid.contains(&id.as_str()) {
                    return Err(format!("ui.order.sidebar: {} is not a section of the side panel. The sections are {}", id, valid.join(", ")));
                }
                if ui.order_sidebar.contains(&id) {
                    return Err(format!("ui.order.sidebar names {} twice", id));
                }
                ui.order_sidebar.push(id);
            }
        }
    }
    if let Some(v) = map.get("density").filter(|v| !v.is_null()) {
        ui.density = match v.as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("comfortable") => Density::Comfortable,
            Some("compact") => Density::Compact,
            _ => return Err("ui.density must be comfortable or compact".to_string()),
        };
    }
    if let Some(v) = map.get("tokens").filter(|v| !v.is_null()) {
        let tokens = v.as_object().ok_or("ui.tokens must be an object from token name to value")?;
        for (name, value) in tokens {
            let value = value.as_str().ok_or_else(|| format!("ui.tokens.{} must be text", name))?.trim().to_string();
            check_token(name, &value)?;
            ui.tokens.push((name.clone(), value));
        }
    }
    if let Some(v) = map.get("css").filter(|v| !v.is_null()) {
        let label = v.as_str().ok_or("ui.css must be a file name inside the mod folder")?.trim().to_string();
        let relative = crate::apps::clean_relative(&label).map_err(|e| format!("ui.css: {}", e))?;
        if relative.extension().map(|e| e.to_ascii_lowercase()) != Some("css".into()) {
            return Err(format!("ui.css {} is not a .css file", label));
        }
        let path = dir.join(&relative);
        if path.is_file() {
            let inside = match (path.canonicalize(), dir.canonicalize()) {
                (Ok(p), Ok(d)) => p.starts_with(d),
                _ => false,
            };
            if !inside {
                return Err(format!("ui.css {} is outside the mod folder", label));
            }
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if size > 64 * 1024 {
                return Err(format!("ui.css {} is larger than 64 KB", label));
            }
            let text = fs::read_to_string(&path).map_err(|e| format!("ui.css {} cannot be read: {}", label, e))?;
            check_css(&text).map_err(|e| format!("ui.css {}: {}", label, e))?;
            ui.css_text = text;
        } else {
            warnings.push(format!("the css file {} is missing; the desktop keeps its own style", label));
        }
        ui.css = Some(label);
    }
    if let Some(v) = map.get("panels").filter(|v| !v.is_null()) {
        let list = v.as_array().ok_or("ui.panels must be a list")?;
        if list.len() > 4 {
            return Err("ui.panels holds at most 4 panels".to_string());
        }
        for (i, item) in list.iter().enumerate() {
            let obj = item.as_object().ok_or_else(|| format!("ui.panels[{}] must be an object", i))?;
            let text = |key: &str| obj.get(key).and_then(Value::as_str).map(str::trim).unwrap_or("");
            let id = text("id").to_string();
            let id_ok = !id.is_empty() && id.len() <= 32 && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
            if !id_ok {
                return Err(format!("ui.panels[{}].id must be 1 to 32 lower case letters, digits, - or _", i));
            }
            if ui.panels.iter().any(|p| p.id == id) {
                return Err(format!("ui.panels names the id {} twice", id));
            }
            let title = clean_text(&format!("ui.panels[{}].title", i), text("title"), 80)?;
            let app = text("app").to_string();
            if !crate::apps::valid_name(&app) {
                return Err(format!("ui.panels[{}].app \"{}\" is not an app name (letters, digits, - _ and .)", i, app));
            }
            let place = match text("place") {
                "" | "side" => "side".to_string(),
                "bottom" => "bottom".to_string(),
                other => return Err(format!("ui.panels[{}].place {} is not side or bottom", i, other)),
            };
            ui.panels.push(UiPanel { id, title, app, place });
        }
    }
    Ok(ui)
}

/// Warnings for the panels of a mod whose app is not installed. Checked when the mod goes on, not when it is parsed.
pub fn check_panels(ctx: &Ctx, module: &Mod) -> Vec<String> {
    module.ui.panels.iter().filter(|p| crate::apps::find(ctx, &p.app).is_none())
        .map(|p| format!("the panel {} shows the app {}, which is not installed; /app install adds it", p.id, p.app)).collect()
}

/// The `ui` data a front end reads: the active mod's block with the stylesheet text inlined, and the registry.
/// Every field except `components` is null while no mod is active.
pub fn ui_json(ctx: &Ctx) -> Value {
    let module = active(ctx).and_then(|folder| open(ctx, &folder).ok());
    match module {
        Some(m) => {
            let mut value = m.ui.to_json();
            value["mod"] = json!(m.folder);
            value["icons"] = crate::modhost::icons_json(&m.icons);
            value["components"] = components_json();
            value
        }
        None => json!({"mod": null, "hide": null, "labels": null, "order": null, "density": null, "tokens": null,
                       "css": null, "panels": null, "icons": null, "components": components_json()}),
    }
}

/// The text behind `/mod show`: the ui block of the active mod.
pub fn show(ctx: &Ctx) -> String {
    let Some(folder) = active(ctx) else { return "no mod is active. /mod on NAME turns one on.\n".to_string() };
    match open(ctx, &folder) {
        Ok(m) if m.ui.is_empty() => format!("mod {} has no ui block. /mod components lists what a ui block can change.\n", folder),
        Ok(m) => {
            let mut value = m.ui.to_json();
            if let Some(css) = value["css"].as_str() {
                value["css"] = json!(format!("{} bytes", css.len()));
            }
            format!("mod {} · ui\n{}\n", folder, serde_json::to_string_pretty(&value).unwrap_or_default())
        }
        Err(e) => format!("mod {} is refused: {}\n", folder, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn ctx() -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-mods-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        crate::config::load(&root)
    }

    fn write_mod(ctx: &Ctx, folder: &str, manifest: Value) {
        let dir = mods_dir(ctx).join(folder);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(MANIFEST), serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    }

    #[test]
    fn a_manifest_carries_theme_picture_layout_keys_and_startup() {
        let ctx = ctx();
        let dir = mods_dir(&ctx).join("warm");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("picture.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();
        let manifest = json!({
            "name": "Warm Paper", "version": "1.2.0", "description": "a warm light look",
            "theme": {"ink": "#010203", "clay": "FF0000"},
            "picture": "picture.png", "layout": "compact",
            "keys": {"sidebar": "ctrl+y", "copy_last": "alt+1"}, "startup": "welcome"
        });
        write_mod(&ctx, "warm", manifest);
        let m = open(&ctx, "warm").unwrap();
        assert_eq!((m.folder.as_str(), m.name.as_str(), m.version.as_str()), ("warm", "Warm Paper", "1.2.0"));
        assert_eq!(m.layout, Layout::Compact);
        assert_eq!(m.theme, vec![("clay".to_string(), (255, 0, 0)), ("ink".to_string(), (1, 2, 3))]);
        assert_eq!(m.keys, vec![(Action::CopyLast, "alt+1".to_string()), (Action::Sidebar, "ctrl+y".to_string())]);
        assert_eq!(m.startup, "welcome");
        assert!(m.picture.as_ref().unwrap().is_file());
        let palette = crate::theme::Palette::DEFAULT.with(&m.theme).unwrap();
        assert_eq!((palette.ink, palette.clay), ((1, 2, 3), (255, 0, 0)));
    }

    #[test]
    fn a_broken_manifest_is_refused_with_the_line() {
        let ctx = ctx();
        for (folder, text, wanted) in [
            ("json", "{nope".to_string(), "not valid JSON"),
            ("name", json!({"version": "1"}).to_string(), "no name"),
            ("colour", json!({"name": "x", "theme": {"pink": "#FF00FF"}}).to_string(), "not one of"),
            ("hex", json!({"name": "x", "theme": {"ink": "#12"}}).to_string(), "not a hex colour"),
            ("layout", json!({"name": "x", "layout": "wide"}).to_string(), "not side, top or compact"),
            ("action", json!({"name": "x", "keys": {"launch": "ctrl+l"}}).to_string(), "key action"),
            ("picture", json!({"name": "x", "picture": "a.gif"}).to_string(), "not a .png"),
        ] {
            let dir = mods_dir(&ctx).join(folder);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(MANIFEST), text).unwrap();
            let error = open(&ctx, folder).unwrap_err();
            assert!(error.contains(wanted), "{}: {}", folder, error);
        }
    }

    #[test]
    fn a_key_collision_and_the_fixed_keys_are_refused() {
        let ctx = ctx();
        let collision = json!({"name": "x", "keys": {"sidebar": "f1"}});
        write_mod(&ctx, "collision", collision);
        let error = open(&ctx, "collision").unwrap_err();
        assert!(error.contains("f1") && error.contains("help") && error.contains("sidebar"), "{}", error);

        let duplicate = json!({"name": "x", "keys": {"sidebar": "ctrl+x", "palette": "ctrl+x"}});
        write_mod(&ctx, "duplicate", duplicate);
        let error = open(&ctx, "duplicate").unwrap_err();
        assert!(error.contains("ctrl+x") && error.contains("sidebar") && error.contains("palette"), "{}", error);

        for fixed in ["esc", "ctrl+c", "f5", "f6"] {
            let manifest = json!({"name": "x", "keys": {"sidebar": fixed}});
            write_mod(&ctx, fixed.replace('+', "-").as_str(), manifest);
            let error = open(&ctx, &fixed.replace('+', "-")).unwrap_err();
            assert!(error.contains("cannot be changed"), "{}: {}", fixed, error);
        }
    }

    #[test]
    fn a_missing_picture_is_a_warning_and_the_mod_still_loads() {
        let ctx = ctx();
        let manifest = json!({"name": "x", "picture": "missing.png", "theme": {"sea": "#00FF00"}});
        write_mod(&ctx, "nopicture", manifest);
        let m = open(&ctx, "nopicture").unwrap();
        assert_eq!(m.theme, vec![("sea".to_string(), (0, 255, 0))]);
        assert!(m.picture.as_ref().unwrap().ends_with("missing.png"));
        assert!(m.warnings.iter().any(|w| w.contains("missing") && w.contains("default picture")), "{:?}", m.warnings);
    }

    #[test]
    fn a_model_written_folder_has_a_prompt_and_can_be_removed() {
        let ctx = ctx();
        let (name, prompt) = new_request(&ctx, "use this picture as background");
        assert!(name.starts_with("use-this-picture"), "{}", name);
        assert!(prompt.contains(".penelope-mod.json") && prompt.contains(&name) && prompt.contains("#RRGGBB"), "{}", prompt);
        let dir = mods_dir(&ctx).join(&name);
        fs::write(dir.join("picture.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();
        fs::write(dir.join(MANIFEST), json!({"name": name, "picture": "picture.png", "layout": "top"}).to_string()).unwrap();
        let m = open(&ctx, &name).unwrap();
        assert_eq!(m.layout, Layout::Top);
        assert!(remove(&ctx, &name).unwrap().contains("removed"));
        assert!(!dir.exists() && open(&ctx, &name).is_err());
    }

    #[test]
    fn keys_move_defaults_and_refuse_another_actions_key() {
        let keys = Keys::default();
        assert_eq!(keys.action_for("ctrl+b"), Some(Action::Sidebar));
        assert_eq!(keys.action_for("alt+left"), Some(Action::TabPrev));
        let moved = keys.with(&[(Action::Sidebar, "ctrl+y".to_string())]).unwrap();
        assert_eq!(moved.action_for("ctrl+y"), Some(Action::Sidebar));
        assert_eq!(moved.action_for("ctrl+b"), None);
        assert!(moved.is_displaced_default("ctrl+b") && !moved.is_displaced_default("ctrl+p"));
        assert_eq!(moved.binding(Action::Sidebar), "ctrl+y");
        assert!(keys.with(&[(Action::Sidebar, "f1".to_string())]).is_err());
        assert!(normalize_key("ctrl+shift+b").is_err());
        assert!(normalize_key("a").is_err());
        assert_eq!(normalize_key("CTRL+B").unwrap(), "ctrl+b");
        assert_eq!(normalize_key("#") , Err("# is not a letter, a digit or f1 to f12".to_string()));
    }

    fn ui_mod(ctx: &Ctx, folder: &str, ui: Value) -> Result<Mod, String> {
        write_mod(ctx, folder, json!({"name": folder, "ui": ui}));
        open(ctx, folder)
    }

    #[test]
    fn a_ui_block_is_parsed_into_the_mod() {
        let ctx = ctx();
        let dir = mods_dir(&ctx).join("full");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("desktop.css"), ".top { background: url(\"data:image/png;base64,AAAA\"); }").unwrap();
        let ui = json!({
            "hide": ["tabs", "panel.plan", "rail.eval"], "labels": {"home.logo": "ITHAKA", "panel.tokens": "Spend"},
            "order": {"sidebar": ["panel.tokens", "panel.context"]}, "density": "compact",
            "tokens": {"accent": "#E8825A", "radius": "6px", "font_size": "0.9rem", "font": "\"Inter\", sans-serif"},
            "css": "desktop.css",
            "panels": [{"id": "view", "title": "Viewer", "app": "viewer", "place": "bottom"}]
        });
        let m = ui_mod(&ctx, "full", ui).unwrap();
        assert_eq!(m.ui.hide, vec!["tabs", "panel.plan", "rail.eval"]);
        assert!(m.ui.hidden("tabs") && !m.ui.hidden("footer"));
        assert_eq!(m.ui.label("home.logo", "P E N E L O P E"), "ITHAKA");
        assert_eq!(m.ui.label("home.tagline", "x"), "x");
        assert_eq!(m.ui.order_sidebar, vec!["panel.tokens", "panel.context"]);
        assert!(m.ui.compact());
        assert_eq!(m.ui.tokens.len(), 4);
        assert!(m.ui.css_text.contains("data:image/png"));
        assert_eq!((m.ui.panels[0].id.as_str(), m.ui.panels[0].place.as_str()), ("view", "bottom"));
        assert!(!m.ui.is_empty() && m.ui.summary().contains("3 hidden"));
        assert!(check_panels(&ctx, &m)[0].contains("viewer"), "an app that is not installed is a warning at activation");
        assert!(open(&ctx, "full").unwrap().warnings.is_empty());
    }

    #[test]
    fn an_unknown_component_is_refused_and_the_error_names_the_valid_ids() {
        let ctx = ctx();
        for (field, ui) in [("hide", json!({"hide": ["tabz"]})), ("labels", json!({"labels": {"nope": "x"}})),
                            ("order.sidebar", json!({"order": {"sidebar": ["nope"]}}))] {
            let error = ui_mod(&ctx, field, ui).unwrap_err();
            assert!(error.contains(field) && error.contains("home.logo") && error.contains("side.tokens") && error.contains("panel.tokens"), "{}", error);
        }
        let error = ui_mod(&ctx, "desktop-only", json!({"order": {"sidebar": ["header"]}})).unwrap_err();
        assert!(error.contains("not a section of the side panel") && error.contains("panel.subagents"), "{}", error);
        assert!(ui_mod(&ctx, "twice", json!({"order": {"sidebar": ["panel.plan", "panel.plan"]}})).unwrap_err().contains("twice"));
        assert!(ui_mod(&ctx, "rail-order", json!({"order": {"rail": ["rail.chat"]}})).unwrap_err().contains("Only sidebar"));
        assert!(ui_mod(&ctx, "composer", json!({"hide": ["composer"]})).unwrap_err().contains("cannot be hidden"));
        assert!(ui_mod(&ctx, "field", json!({"colour": 1})).unwrap_err().contains("not a field"));
        assert!(ui_mod(&ctx, "density", json!({"density": "tiny"})).unwrap_err().contains("comfortable or compact"));
    }

    #[test]
    fn labels_tokens_and_panels_are_checked() {
        let ctx = ctx();
        let long = "x".repeat(81);
        assert!(ui_mod(&ctx, "long", json!({"labels": {"tabs": long}})).unwrap_err().contains("80"));
        assert!(ui_mod(&ctx, "ctrl", json!({"labels": {"tabs": "a\u{7}b"}})).unwrap_err().contains("control"));
        assert!(ui_mod(&ctx, "ok80", json!({"labels": {"tabs": "x".repeat(80)}})).is_ok());
        for (name, value, wanted) in [("accent", "red", "hex colour"), ("accent", "#12", "hex colour"), ("radius", "8", "size"),
                                      ("radius", "8em", "size"), ("font_size", "1e3px", "size"), ("font", "Inter; color: red", "font family"),
                                      ("font", "a{b}", "font family"), ("shadow", "#000000", "not a token")] {
            let error = ui_mod(&ctx, "token", json!({"tokens": {name: value}})).unwrap_err();
            assert!(error.contains(wanted), "{} = {}: {}", name, value, error);
        }
        assert!(ui_mod(&ctx, "tok-ok", json!({"tokens": {"bg": "#fff", "text": "#11223344", "mono_font": "'Fira Code', monospace", "radius": "0.5rem"}})).is_ok());
        for (panel, wanted) in [(json!({"id": "A b", "title": "t", "app": "viewer"}), "lower case"),
                                (json!({"id": "a", "title": "t", "app": "../x"}), "not an app name"),
                                (json!({"id": "a", "title": "t", "app": "viewer", "place": "top"}), "side or bottom"),
                                (json!({"id": "a", "title": "", "app": "viewer"}), "empty")] {
            let error = ui_mod(&ctx, "panel", json!({"panels": [panel]})).unwrap_err();
            assert!(error.contains(wanted), "{}", error);
        }
    }

    #[test]
    fn a_stylesheet_that_can_load_or_run_anything_is_refused() {
        let ctx = ctx();
        let dir = mods_dir(&ctx).join("sheet");
        fs::create_dir_all(&dir).unwrap();
        for (css, wanted) in [("@import \"https://x.test/a.css\";", "@import"),
                              ("a { background: url(https://x.test/a.png) }", "url("),
                              ("a { background: url( 'http://x.test/a.png' ) }", "url("),
                              ("a { background: url(data:text/html;base64,AAAA) }", "url("),
                              ("a { background: URL(//x.test/a.png) }", "url("),
                              ("a { width: expression(alert(1)) }", "expression("),
                              ("a { background: image-set(\"a.png\" 1x) }", "image-set("),
                              ("a { behavior: url(x.htc) }", "behavior:"),
                              ("a { background: javascript:alert(1) }", "javascript:"),
                              ("</style><script>x</script>", "<"),
                              ("\\75rl(https://x.test/a.png)", "backslash")] {
            fs::write(dir.join("a.css"), css).unwrap();
            let error = open_with(&ctx, "sheet", json!({"css": "a.css"})).unwrap_err();
            assert!(error.contains(wanted), "{}: {}", css, error);
        }
        fs::write(dir.join("a.css"), "a::before { quotes: \"\\2022\"; background: url(\"data:image/png;base64,AAAA\"); }").unwrap();
        assert!(open_with(&ctx, "sheet", json!({"css": "a.css"})).is_ok(), "a string escape and a data:image url are fine");
    }

    #[test]
    fn a_stylesheet_may_not_style_the_dialogs_or_hide_with_important() {
        for (css, wanted) in [("a::before { content: \"x\" }", "content"),
                              (".modal { color: red }", ".modal"), ("div.modal.open { color: red }", ".modal"),
                              ("#ask-modal { color: red }", "#ask-modal"), ("#approval-modal, b { color: red }", "#approval-modal"),
                              ("#dialog-modal { color: red }", "#dialog-modal"), ("dialog { color: red }", "dialog"),
                              ("[role=\"dialog\"] { color: red }", "dialog"), ("@media (min-width: 1px) { .opt { color: red } }", ".opt"),
                              (".perm:hover { color: red }", ".perm"),
                              ("a { display: none !important }", "display"), ("a { opacity : 0 ! important; }", "opacity"),
                              ("a { visibility: hidden!important }", "visibility"), ("a { pointer-events: none !IMPORTANT }", "pointer-events")] {
            let error = check_css(css).unwrap_err();
            assert!(error.contains(wanted), "{}: {}", css, error);
        }
        for css in [".modals { color: red }", ".option { color: red }", "#modal-x { color: red }", "a { color: red !important }",
                    "a { display: none }", "a { background: url(\"data:image/png;base64,AA;BB\") }", "/* .modal { content: 1 } */ a { color: red }",
                    "a { font-family: \"dialog\" }", "@keyframes x { from { opacity: 0 } to { opacity: 1 } }"] {
            assert!(check_css(css).is_ok(), "{}: {:?}", css, check_css(css));
        }
    }

    fn open_with(ctx: &Ctx, folder: &str, ui: Value) -> Result<Mod, String> {
        write_mod(ctx, folder, json!({"name": folder, "ui": ui}));
        open(ctx, folder)
    }

    #[test]
    fn a_stylesheet_has_a_size_and_a_place() {
        let ctx = ctx();
        let dir = mods_dir(&ctx).join("size");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("big.css"), "a{}\n".repeat(20_000)).unwrap();
        assert!(open_with(&ctx, "size", json!({"css": "big.css"})).unwrap_err().contains("64 KB"));
        fs::write(dir.join("ok.css"), ":root { --x: 1 } a { color: red } /* fine */\nb { background: url(#mask) }").unwrap();
        assert!(open_with(&ctx, "size", json!({"css": "ok.css"})).is_ok());
        assert!(open_with(&ctx, "size", json!({"css": "../other.css"})).unwrap_err().contains("escapes"));
        assert!(open_with(&ctx, "size", json!({"css": "/etc/passwd.css"})).unwrap_err().contains("absolute"));
        assert!(open_with(&ctx, "size", json!({"css": "style.txt"})).unwrap_err().contains(".css"));
        let missing = open_with(&ctx, "size", json!({"css": "gone.css"})).unwrap();
        assert!(missing.warnings.iter().any(|w| w.contains("gone.css")));
    }

    #[test]
    fn ui_json_has_a_fixed_shape_and_nulls_without_a_mod() {
        let ctx = ctx();
        let none = ui_json(&ctx);
        for key in ["mod", "hide", "labels", "order", "density", "tokens", "css", "panels"] {
            assert!(none[key].is_null(), "{}", key);
        }
        assert_eq!(none["components"].as_array().unwrap().len(), ui_components().len());

        let dir = mods_dir(&ctx).join("shape");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("d.css"), ".brand { color: #fff }").unwrap();
        write_mod(&ctx, "shape", json!({"name": "shape", "ui": {"hide": ["footer"], "labels": {"tabs": "Sessions"}, "css": "d.css",
            "order": {"sidebar": ["panel.tokens"]}, "tokens": {"accent": "#010203"}, "panels": [{"id": "v", "title": "V", "app": "viewer"}]}}));
        set_active(&ctx, Some("shape")).unwrap();
        let v = ui_json(&ctx);
        assert_eq!(v["mod"], "shape");
        assert_eq!(v["hide"], json!(["footer"]));
        assert_eq!(v["labels"], json!({"tabs": "Sessions"}));
        assert_eq!(v["order"], json!({"sidebar": ["panel.tokens"]}));
        assert_eq!(v["density"], "comfortable");
        assert_eq!(v["tokens"], json!({"accent": "#010203"}));
        assert_eq!(v["css"], ".brand { color: #fff }");
        assert_eq!(v["panels"], json!([{"id": "v", "title": "V", "app": "viewer", "place": "side"}]));
        let first = &v["components"][0];
        assert!(first["id"].is_string() && first["surface"].is_string() && first["what"].is_string());

        write_mod(&ctx, "plain", json!({"name": "plain", "layout": "top"}));
        set_active(&ctx, Some("plain")).unwrap();
        let plain = ui_json(&ctx);
        assert_eq!((plain["hide"].clone(), plain["css"].clone(), plain["density"].clone()), (json!([]), Value::Null, json!("comfortable")));
        assert!(show(&ctx).contains("no ui block"));
        set_active(&ctx, Some("shape")).unwrap();
        assert!(show(&ctx).contains("\"footer\"") && show(&ctx).contains("bytes"));
    }

    #[test]
    fn the_registry_lists_real_components_once_and_the_prompt_names_them() {
        let all = ui_components();
        let mut ids: Vec<&str> = all.iter().map(|c| c.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), all.len(), "an id appears twice");
        assert!(all.iter().all(|c| ["cli", "desktop", "both"].contains(&c.surface) && !c.what.is_empty()));
        assert!(all.iter().any(|c| c.surface == "cli") && all.iter().any(|c| c.surface == "desktop"));
        let text = components_text();
        assert!(all.iter().all(|c| text.contains(c.id)));
        let ctx = ctx();
        let (_, prompt) = new_request(&ctx, "hide the tabs");
        assert!(all.iter().all(|c| prompt.contains(c.id)) && prompt.contains("ui:") && prompt.contains("accent"), "{}", prompt);
        let tool = crate::spec::TOOLS.iter().find(|t| t.name == "mod_new").unwrap();
        assert!(all.iter().all(|c| tool.description.contains(c.id)), "mod_new must name every component id");
    }

    #[test]
    fn the_doc_table_lists_every_component_with_its_surface() {
        let doc = include_str!("../../docs/MODS.md");
        for c in ui_components() {
            assert!(doc.contains(&format!("| `{}` | {} |", c.id, c.surface)), "docs/MODS.md misses {} ({})", c.id, c.surface);
        }
        let rows = doc.lines().filter(|l| l.starts_with("| `") && (l.contains("| cli |") || l.contains("| desktop |") || l.contains("| both |"))).count();
        assert_eq!(rows, ui_components().len(), "a row of the doc table names a component that does not exist");
    }

    #[test]
    fn the_registry_remembers_one_name() {
        let ctx = ctx();
        assert_eq!(active(&ctx), None);
        set_active(&ctx, Some("warm")).unwrap();
        assert_eq!(active(&ctx), Some("warm".to_string()));
        assert!(registry(&ctx).is_file());
        set_active(&ctx, None).unwrap();
        assert_eq!(active(&ctx), None);
    }
}
