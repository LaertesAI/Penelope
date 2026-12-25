//! Function mods: a mod whose manifest names `main`, a JavaScript file. Penelope Desktop runs it in a Web Worker inside
//! a sandboxed frame (`ui/mod-host.js`). This module holds what the window may not decide: the checks of the manifest and
//! the SVG icons, the yes of the person and the hash it is bound to, and the storage of a mod.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// The rights a code mod can ask for, with the sentence the person reads before the yes.
pub const PERMISSIONS: &[(&str, &str)] = &[
    ("events", "Sieht, wann Antworten und Werkzeuge beginnen und enden, mit Dauer, Tokens und Kosten. Keine Inhalte."),
    ("read:messages", "Liest den Text deiner Nachrichten und der Antworten."),
    ("ui", "Zeigt Knöpfe und Anzeigen in Seitenleiste, Kopfzeile, Eingabebereich, Statuszeile und Nachrichtenmenü."),
    ("panels", "Zeigt eigene Panels."),
    ("commands", "Fügt eigene Slash-Befehle hinzu."),
    ("composer", "Schreibt Text ins Eingabefeld. Gesendet wird erst, wenn du klickst."),
    ("storage", "Speichert bis zu 64 KB eigene Daten."),
];

/// The events of the window a mod can hear. All but `click` and `command` need the right `events`.
pub const EVENTS: &[&str] = &[
    "session_open", "answer_start", "answer_end", "tool_start", "tool_end", "message_sent", "blob_state", "team_message",
    "theme_changed", "project_changed", "click", "command",
];

/// The places where `ui.icons` may put a picture: fixed icons of the window, and the items of the mod itself.
pub const ICON_PLACES: &[&str] = &[
    "nav.blobs", "nav.factories", "nav.memory", "nav.apps", "nav.settings", "header.sidebar", "header.menu",
    "slot.sidebar", "slot.header", "slot.composer", "slot.status", "slot.message", "slot.panel",
];

const MAX_SVG: usize = 8 * 1024;
const MAX_SVG_ELEMENTS: usize = 200;
const MAX_MAIN: u64 = 256 * 1024;
const MAX_FILES: usize = 100;
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_STORAGE: usize = 64 * 1024;

/// What the manifest says about code and icons.
#[derive(Debug, Default, PartialEq)]
pub struct Extras {
    pub main: Option<String>,
    pub permissions: Vec<String>,
    /// (place, checked SVG).
    pub icons: Vec<(String, String)>,
}

const SVG_ELEMENTS: &[&str] = &["svg", "g", "path", "circle", "ellipse", "rect", "line", "polyline", "polygon"];
const SVG_ATTRIBUTES: &[&str] = &[
    "xmlns", "viewBox", "width", "height", "d", "cx", "cy", "r", "rx", "ry", "x", "y", "x1", "y1", "x2", "y2", "points", "fill", "stroke",
    "stroke-width", "stroke-linecap", "stroke-linejoin", "stroke-miterlimit", "stroke-dasharray", "stroke-dashoffset", "fill-rule",
    "clip-rule", "opacity", "fill-opacity", "stroke-opacity", "transform", "aria-hidden",
];
const XMLNS: &str = "http://www.w3.org/2000/svg";

/// Reads an icon and writes it again from what was understood: drawing elements and plain attributes only, every colour
/// turned into `currentColor`. Text of the file never reaches the window.
pub fn check_svg(text: &str) -> Result<String, String> {
    if text.len() > MAX_SVG {
        return Err("the svg is larger than 8 KB".to_string());
    }
    let mut src = text.trim_start_matches('\u{feff}').trim().to_string();
    if src.starts_with("<?xml") {
        let end = src.find("?>").ok_or("the xml declaration is not closed")?;
        src = src[end + 2..].trim_start().to_string();
    }
    while let Some(at) = src.find("<!--") {
        let end = src[at + 4..].find("-->").ok_or("a comment is not closed")?;
        src.replace_range(at..at + 4 + end + 3, "");
    }
    if src.contains("<!") || src.contains("<?") {
        return Err("the svg holds a declaration (<! or <?), which an icon may not have".to_string());
    }
    if src.contains('&') {
        return Err("the svg holds &, and entities are not allowed".to_string());
    }
    let mut rest = src.trim();
    let mut stack: Vec<String> = Vec::new();
    let mut out = String::new();
    let (mut elements, mut roots) = (0usize, 0usize);
    while !rest.is_empty() {
        let at = rest.find('<').ok_or("the svg holds text outside its elements")?;
        if !rest[..at].trim().is_empty() {
            return Err("the svg holds text, and an icon draws only".to_string());
        }
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix('/') {
            let end = after.find('>').ok_or("a tag is not closed")?;
            let name = after[..end].trim();
            if stack.pop().as_deref() != Some(name) {
                return Err(format!("the element {} is not closed in order", name));
            }
            out.push_str(&format!("</{}>", name));
            rest = after[end + 1..].trim_start();
            continue;
        }
        let name_end = rest.find(|c: char| c.is_whitespace() || c == '/' || c == '>').ok_or("a tag is not closed")?;
        let name = rest[..name_end].to_string();
        if !SVG_ELEMENTS.contains(&name.as_str()) {
            return Err(format!("the element <{}> is not allowed; an icon may use {}", name, SVG_ELEMENTS.join(", ")));
        }
        if stack.is_empty() {
            roots += 1;
            if name != "svg" {
                return Err("the file does not start with <svg>".to_string());
            }
            if roots > 1 {
                return Err("an icon is one <svg>".to_string());
            }
        } else if name == "svg" {
            return Err("an svg inside an svg is not allowed".to_string());
        }
        elements += 1;
        if elements > MAX_SVG_ELEMENTS {
            return Err("the svg holds more than 200 elements".to_string());
        }
        rest = rest[name_end..].trim_start();
        let mut attributes: Vec<(String, String)> = Vec::new();
        let empty = loop {
            if let Some(after) = rest.strip_prefix("/>") {
                rest = after;
                break true;
            }
            if let Some(after) = rest.strip_prefix('>') {
                rest = after;
                break false;
            }
            let eq = rest.find('=').ok_or("a tag is not closed")?;
            let key = rest[..eq].trim().to_string();
            if !SVG_ATTRIBUTES.contains(&key.as_str()) {
                return Err(format!("the attribute {} is not allowed in an icon", key.chars().take(40).collect::<String>()));
            }
            let after = rest[eq + 1..].trim_start();
            let quote = after.chars().next().filter(|c| *c == '"' || *c == '\'').ok_or("an attribute value is not quoted")?;
            let end = after[1..].find(quote).ok_or("an attribute value is not closed")?;
            let value = &after[1..1 + end];
            if value.to_ascii_lowercase().contains("url(") {
                return Err("an icon may not use url(".to_string());
            }
            let fine = if key == "xmlns" { value == XMLNS } else {
                value.chars().all(|c| c.is_ascii_alphanumeric() || c.is_ascii_whitespace() || ".,#%()+-".contains(c))
            };
            if !fine {
                return Err(format!("the value of {} is not allowed", key));
            }
            if attributes.iter().any(|(k, _)| k == &key) {
                return Err(format!("the attribute {} stands twice", key));
            }
            attributes.push((key, value.to_string()));
            rest = after[end + 2..].trim_start();
        };
        out.push('<');
        out.push_str(&name);
        for (key, value) in &attributes {
            let value = if (key == "fill" || key == "stroke") && value != "none" { "currentColor" } else { value.as_str() };
            out.push_str(&format!(" {}=\"{}\"", key, value));
        }
        if name == "svg" {
            if !attributes.iter().any(|(k, _)| k == "fill") {
                out.push_str(" fill=\"currentColor\"");
            }
            if !attributes.iter().any(|(k, _)| k == "aria-hidden") {
                out.push_str(" aria-hidden=\"true\"");
            }
        }
        if empty {
            out.push_str("/>");
        } else {
            out.push('>');
            stack.push(name);
        }
        rest = rest.trim_start();
    }
    if !stack.is_empty() {
        return Err(format!("the element {} is not closed", stack.join(", ")));
    }
    if roots == 0 {
        return Err("the file holds no <svg>".to_string());
    }
    Ok(out)
}

/// A file named by the manifest: relative, inside the mod folder also after links, and not larger than `max`.
fn mod_file(dir: &Path, label: &str, extension: &str, max: u64) -> Result<Option<String>, String> {
    let relative = crate::apps::clean_relative(label)?;
    if !relative.extension().is_some_and(|e| e.eq_ignore_ascii_case(extension)) {
        return Err(format!("{} is not a .{} file", label, extension));
    }
    let path = dir.join(&relative);
    if !path.is_file() {
        return Ok(None);
    }
    let inside = matches!((path.canonicalize(), dir.canonicalize()), (Ok(p), Ok(d)) if p.starts_with(&d));
    if !inside {
        return Err(format!("{} is outside the mod folder", label));
    }
    if fs::metadata(&path).map(|m| m.len()).unwrap_or(u64::MAX) > max {
        return Err(format!("{} is larger than {} KB", label, max / 1024));
    }
    fs::read_to_string(&path).map(Some).map_err(|e| format!("{} cannot be read: {}", label, e))
}

/// Checks `main`, `permissions` and `ui.icons` of a manifest.
pub fn parse_extras(dir: &Path, object: &serde_json::Map<String, Value>) -> Result<Extras, String> {
    let mut extras = Extras::default();
    match object.get("main") {
        None | Some(Value::Null) => {}
        Some(Value::String(label)) => {
            mod_file(dir, label.trim(), "js", MAX_MAIN).map_err(|e| format!("main: {}", e))?
                .ok_or_else(|| format!("main: the file {} is missing", label))?;
            extras.main = Some(label.trim().to_string());
        }
        Some(_) => return Err("main must be a .js file name inside the mod folder".to_string()),
    }
    if let Some(value) = object.get("permissions").filter(|v| !v.is_null()) {
        let list = value.as_array().ok_or("permissions must be a list")?;
        for item in list {
            let name = item.as_str().unwrap_or("");
            if !PERMISSIONS.iter().any(|(id, _)| *id == name) {
                let ids: Vec<&str> = PERMISSIONS.iter().map(|(id, _)| *id).collect();
                return Err(format!("permissions: \"{}\" is not a permission. The permissions are {}", name, ids.join(", ")));
            }
            if !extras.permissions.iter().any(|p| p == name) {
                extras.permissions.push(name.to_string());
            }
        }
        if extras.main.is_none() && !extras.permissions.is_empty() {
            return Err("permissions without main: only a mod with code asks for rights".to_string());
        }
    }
    if let Some(value) = object.get("ui").and_then(|u| u.get("icons")).filter(|v| !v.is_null()) {
        let map = value.as_object().ok_or("ui.icons must be an object from place to .svg file")?;
        for (place, label) in map {
            if !ICON_PLACES.contains(&place.as_str()) {
                return Err(format!("ui.icons: \"{}\" is not a place. The places are {}", place, ICON_PLACES.join(", ")));
            }
            let label = label.as_str().ok_or_else(|| format!("ui.icons.{} must be a file name", place))?;
            let text = mod_file(dir, label, "svg", MAX_SVG as u64).map_err(|e| format!("ui.icons.{}: {}", place, e))?
                .ok_or_else(|| format!("ui.icons.{}: the file {} is missing", place, label))?;
            extras.icons.push((place.clone(), check_svg(&text).map_err(|e| format!("ui.icons.{}: {}", place, e))?));
        }
    }
    if extras.main.is_some() {
        // a code mod runs beside the look mod, so it may not bring a look of its own
        let looks = ["theme", "layout", "keys", "picture"].iter().any(|k| object.get(*k).is_some_and(|v| !v.is_null()))
            || object.get("ui").and_then(Value::as_object).is_some_and(|u| u.keys().any(|k| k != "icons"));
        if looks {
            return Err("a mod with main may not change the look (theme, layout, keys, picture, ui beside icons); put the look into a second mod".to_string());
        }
    }
    Ok(extras)
}

/// The hash of every file of the mod folder, names and contents. A link is refused: its target could change unseen.
fn folder_hash(dir: &Path) -> Result<String, String> {
    fn walk(base: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
        for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            let path = entry.path();
            if kind.is_symlink() {
                return Err(format!("{} is a link; a mod with code may hold no link", path.strip_prefix(base).unwrap_or(&path).display()));
            }
            if kind.is_dir() {
                if entry.file_name() != ".git" {
                    walk(base, &path, files)?;
                }
            } else {
                files.push(path);
            }
            if files.len() > MAX_FILES {
                return Err(format!("the mod holds more than {} files", MAX_FILES));
            }
        }
        Ok(())
    }
    if fs::symlink_metadata(dir).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        return Err("the mod folder is a link".to_string());
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files)?;
    files.sort();
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut total = 0u64;
    for file in files {
        total += fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        if total > MAX_BYTES {
            return Err("the mod is larger than 2 MB".to_string());
        }
        let bytes = fs::read(&file).map_err(|e| format!("{} cannot be read: {}", file.display(), e))?;
        let name = file.strip_prefix(dir).unwrap_or(&file).to_string_lossy().replace('\\', "/");
        for part in [name.as_bytes(), &bytes] {
            hash.update(&(part.len() as u64).to_le_bytes());
            hash.update(part);
        }
    }
    Ok(hash.finish().as_ref().iter().map(|b| format!("{:02x}", b)).collect())
}

/// One writer at a time for the files of this module: a second window thread must not drop a yes or a stored value.
static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn writing() -> std::sync::MutexGuard<'static, ()> {
    WRITE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The yes of the person, in the state folder: no tool of a model writes there (`protect::is_protected_path`).
pub fn consent_file() -> PathBuf {
    crate::autoroute::state_dir().join("mods-consent.json")
}

fn key_of(dir: &Path) -> String {
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()).to_string_lossy().to_string()
}

fn read_json(path: &Path) -> Value {
    fs::read_to_string(path).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let folder = path.parent().ok_or("no folder")?;
    fs::create_dir_all(folder).map_err(|e| format!("{} cannot be made: {}", folder.display(), e))?;
    let next = path.with_extension("tmp");
    fs::write(&next, value.to_string()).and_then(|_| fs::rename(&next, path)).map_err(|e| format!("{} cannot be written: {}", path.display(), e))
}

/// A code mod as it is on disk now, with the state the yes gives it: "on", "off", "ask" (never confirmed) or "changed".
struct Found {
    module: crate::mods::Mod,
    dir: PathBuf,
    hash: String,
    state: &'static str,
}

fn state_of(consent: &Value, dir: &Path, hash: &str) -> &'static str {
    let entry = &consent[key_of(dir)];
    match entry["hash"].as_str() {
        None => "ask",
        Some(h) if h != hash => "changed",
        Some(_) if entry["on"].as_bool() == Some(true) => "on",
        Some(_) => "off",
    }
}

fn find(ctx: &Ctx, folder: &str) -> Result<Found, String> {
    let module = crate::mods::open(ctx, folder)?;
    if module.main.is_none() {
        return Err(format!("{} has no code; /mod on {} applies its look", folder, folder));
    }
    let dir = crate::mods::mods_dir(ctx).join(&module.folder);
    let hash = folder_hash(&dir)?;
    let state = state_of(&read_json(&consent_file()), &dir, &hash);
    Ok(Found { module, dir, hash, state })
}

fn permission_rows(permissions: &[String]) -> Value {
    Value::Array(permissions.iter().map(|p| json!({"id": p, "text": PERMISSIONS.iter().find(|(id, _)| id == p).map(|(_, t)| *t).unwrap_or("")})).collect())
}

/// Every code mod for the settings page: rights in plain words, the hash a yes would confirm, the state.
pub fn rows(ctx: &Ctx) -> Value {
    let mut out = Vec::new();
    for row in crate::mods::list(ctx) {
        let Some(module) = row.module else { continue };
        if module.main.is_none() {
            continue;
        }
        out.push(match find(ctx, &row.folder) {
            Ok(f) => json!({"folder": row.folder, "name": f.module.name, "version": f.module.version, "description": f.module.description,
                            "hash": f.hash, "permissions": permission_rows(&f.module.permissions), "state": f.state, "error": Value::Null}),
            Err(e) => json!({"folder": row.folder, "name": module.name, "version": module.version, "description": module.description,
                             "hash": "", "permissions": [], "state": "off", "error": e}),
        });
    }
    json!({"mods": out})
}

/// The yes of the person for exactly the files with this hash. Only the settings page of the window calls it.
pub fn enable(ctx: &Ctx, folder: &str, hash: &str) -> Result<(), String> {
    let found = find(ctx, folder)?;
    if found.hash != hash {
        return Err(format!("{} changed since its rights were shown; look again", folder));
    }
    let _one = writing();
    let mut consent = read_json(&consent_file());
    consent[key_of(&found.dir)] = json!({"hash": hash, "on": true});
    write_json(&consent_file(), &consent)
}

/// Switches a code mod off. The yes for these files stays, so switching it on again does not ask.
pub fn disable(ctx: &Ctx, folder: &str) -> Result<(), String> {
    let module = crate::mods::open(ctx, folder);
    let dir = crate::mods::mods_dir(ctx).join(module.as_ref().map(|m| m.folder.as_str()).unwrap_or(folder.trim()));
    let _one = writing();
    let mut consent = read_json(&consent_file());
    if let Some(entry) = consent.get_mut(key_of(&dir)) {
        entry["on"] = json!(false);
        write_json(&consent_file(), &consent)?;
    }
    Ok(())
}

/// The code mods that run now: on, and unchanged since the yes. The code is returned only from here.
pub fn running(ctx: &Ctx) -> Value {
    let mut out = Vec::new();
    for row in crate::mods::list(ctx) {
        if row.module.as_ref().is_none_or(|m| m.main.is_none()) {
            continue;
        }
        let Ok(found) = find(ctx, &row.folder) else { continue };
        if found.state != "on" {
            continue;
        }
        let main = found.module.main.clone().unwrap_or_default();
        let Ok(Some(code)) = mod_file(&found.dir, &main, "js", MAX_MAIN) else { continue };
        // the text that runs must be the text the yes was for
        if folder_hash(&found.dir).ok().as_deref() != Some(found.hash.as_str()) {
            continue;
        }
        out.push(json!({"folder": found.module.folder, "name": found.module.name, "hash": found.hash, "permissions": found.module.permissions,
                        "code": code, "icons": icons_json(&found.module.icons)}));
    }
    Value::Array(out)
}

pub fn icons_json(icons: &[(String, String)]) -> Value {
    Value::Object(icons.iter().map(|(k, v)| (k.clone(), json!(v))).collect())
}

fn storage_file(ctx: &Ctx, folder: &str) -> Result<PathBuf, String> {
    let found = find(ctx, folder)?;
    if found.state != "on" {
        return Err(format!("{} is not on", folder));
    }
    if !found.module.permissions.iter().any(|p| p == "storage") {
        return Err(format!("{} has no right storage", folder));
    }
    let id: String = ring::digest::digest(&ring::digest::SHA256, key_of(&found.dir).as_bytes()).as_ref().iter().take(16).map(|b| format!("{:02x}", b)).collect();
    Ok(crate::autoroute::state_dir().join("mods-storage").join(format!("{}.json", id)))
}

fn storage_key(key: &str) -> Result<&str, String> {
    if key.is_empty() || key.len() > 64 {
        return Err("a storage key has 1 to 64 bytes".to_string());
    }
    Ok(key)
}

pub fn storage_get(ctx: &Ctx, folder: &str, key: &str) -> Result<Value, String> {
    let all = read_json(&storage_file(ctx, folder)?);
    Ok(all[storage_key(key)?].clone())
}

/// Stores one value; null removes the key. All values of one mod together stay under 64 KB.
pub fn storage_set(ctx: &Ctx, folder: &str, key: &str, value: &Value) -> Result<(), String> {
    let path = storage_file(ctx, folder)?;
    let key = storage_key(key)?;
    let _one = writing();
    let mut all = read_json(&path);
    match (value.is_null(), all.as_object_mut()) {
        (true, Some(map)) => { map.remove(key); }
        _ => all[key] = value.clone(),
    }
    if all.to_string().len() > MAX_STORAGE {
        return Err("the storage of a mod holds at most 64 KB".to_string());
    }
    write_json(&path, &all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn ctx() -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-modhost-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))).join(".penelope");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        crate::config::load(&root)
    }

    fn write_mod(ctx: &Ctx, folder: &str, manifest: Value, main: &str) -> std::path::PathBuf {
        let dir = crate::mods::mods_dir(ctx).join(folder);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(crate::mods::MANIFEST), manifest.to_string()).unwrap();
        fs::write(dir.join("main.js"), main).unwrap();
        dir
    }

    fn manifest(name: &str, permissions: &[&str]) -> Value {
        json!({"name": name, "main": "main.js", "permissions": permissions})
    }

    const SVG: &str = r##"<?xml version="1.0"?><!-- a clock --><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#ff0000" stroke-width="1.8"><circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/></svg>"##;

    #[test]
    fn an_icon_is_rebuilt_from_drawing_elements_and_takes_current_color() {
        let out = check_svg(SVG).unwrap();
        assert!(out.starts_with("<svg ") && out.contains("<circle ") && out.contains("stroke=\"currentColor\"") && out.contains("fill=\"none\""), "{}", out);
        assert!(!out.contains("ff0000") && !out.contains("<!--") && !out.contains("<?xml"), "{}", out);
    }

    #[test]
    fn an_svg_that_can_run_or_load_anything_is_refused() {
        for (svg, wanted) in [
            (r#"<svg><script>alert(1)</script></svg>"#, "script"),
            (r#"<svg onload="alert(1)"><path d="M0 0"/></svg>"#, "onload"),
            (r#"<svg><path d="M0 0" onclick="x()"/></svg>"#, "onclick"),
            (r#"<svg><image href="https://x.test/a.png"/></svg>"#, "image"),
            (r##"<svg><use href="#a"/></svg>"##, "use"),
            (r#"<svg><a href="https://x.test"><path d="M0 0"/></a></svg>"#, "<a>"),
            (r#"<svg><foreignObject><body/></foreignObject></svg>"#, "foreignObject"),
            (r#"<svg><style>*{}</style></svg>"#, "style"),
            (r#"<svg><path style="background:url(x)" d="M0 0"/></svg>"#, "style"),
            (r#"<svg><path fill="url(https://x.test/#a)" d="M0 0"/></svg>"#, "url("),
            (r#"<svg><path d="M0 0" xlink:href="x"/></svg>"#, "xlink:href"),
            (r#"<!DOCTYPE svg [<!ENTITY a "b">]><svg/>"#, "declaration"),
            (r#"<svg><path d="&#x41;"/></svg>"#, "&"),
            (r#"<svg><![CDATA[<script/>]]></svg>"#, "declaration"),
            (r#"<svg><path d="javascript:alert(1)"/></svg>"#, "value"),
            (r#"<svg></svg><svg></svg>"#, "one"),
            (r#"<div></div>"#, "svg"),
            (r#"<svg><path d="M0 0">text</path></svg>"#, "text"),
            (r#"<svg><g></svg>"#, "closed"),
            (r#"<svg><svg/></svg>"#, "svg"),
        ] {
            let error = check_svg(svg).expect_err(svg);
            assert!(error.contains(wanted), "{}: {}", svg, error);
        }
        assert!(check_svg(&format!("<svg><path d=\"{}\"/></svg>", "M0 0 ".repeat(3000))).unwrap_err().contains("8 KB"));
        assert!(check_svg(&format!("<svg>{}</svg>", "<g/>".repeat(300))).unwrap_err().contains("200"));
    }

    #[test]
    fn a_code_mod_names_its_permissions_and_icons_and_keeps_the_look_alone() {
        let ctx = ctx();
        let dir = write_mod(&ctx, "clock", json!({"name": "clock", "main": "main.js", "permissions": ["events", "ui"],
                                                  "ui": {"icons": {"slot.status": "clock.svg"}}}), "1");
        fs::write(dir.join("clock.svg"), SVG).unwrap();
        let m = crate::mods::open(&ctx, "clock").unwrap();
        assert_eq!(m.main.as_deref(), Some("main.js"));
        assert_eq!(m.permissions, vec!["events", "ui"]);
        assert_eq!(m.icons[0].0, "slot.status");

        for (folder, value, wanted) in [
            ("perm", manifest("perm", &["approve"]), "not a permission"),
            ("slot", json!({"name": "slot", "ui": {"icons": {"composer.send": "a.svg"}}}), "not a place"),
            ("path", json!({"name": "path", "main": "../main.js"}), "escapes"),
            ("ext", json!({"name": "ext", "main": "main.sh"}), ".js"),
            ("theme", json!({"name": "theme", "main": "main.js", "theme": {"ink": "#000000"}}), "look"),
            ("css", json!({"name": "css", "main": "main.js", "ui": {"css": "a.css"}}), "look"),
            ("norun", json!({"name": "norun", "permissions": ["ui"]}), "main"),
        ] {
            write_mod(&ctx, folder, value, "1");
            let error = crate::mods::open(&ctx, folder).unwrap_err();
            assert!(error.contains(wanted), "{}: {}", folder, error);
        }
    }

    #[test]
    fn code_runs_only_after_a_yes_for_exactly_these_files() {
        let _state = crate::cursor::test_state("modhost");
        let ctx = ctx();
        let dir = write_mod(&ctx, "meter", manifest("meter", &["events"]), "penelope.on('answer_end', () => {})");
        let row = rows(&ctx)["mods"][0].clone();
        assert_eq!(row["state"], json!("ask"));
        assert!(row["permissions"][0]["text"].as_str().unwrap().contains("beginnen"));
        assert_eq!(running(&ctx), json!([]));

        assert!(enable(&ctx, "meter", "0000").unwrap_err().contains("changed"), "a yes for other files is no yes");
        let hash = row["hash"].as_str().unwrap().to_string();
        enable(&ctx, "meter", &hash).unwrap();
        assert_eq!(rows(&ctx)["mods"][0]["state"], json!("on"));
        assert!(running(&ctx)[0]["code"].as_str().unwrap().contains("answer_end"));

        // any file of the mod, also one the manifest does not name
        for (file, text) in [("main.js", "fetch('x')"), ("extra.js", "1"), (crate::mods::MANIFEST, r#"{"name":"meter","main":"main.js","permissions":["events","read:messages"]}"#)] {
            let before = fs::read(dir.join(file)).ok();
            fs::write(dir.join(file), text).unwrap();
            assert_eq!(rows(&ctx)["mods"][0]["state"], json!("changed"), "{}", file);
            assert_eq!(running(&ctx), json!([]), "{}", file);
            match before {
                Some(old) => fs::write(dir.join(file), old).unwrap(),
                None => fs::remove_file(dir.join(file)).unwrap(),
            }
            assert_eq!(rows(&ctx)["mods"][0]["state"], json!("on"), "{}", file);
        }

        disable(&ctx, "meter").unwrap();
        assert_eq!(rows(&ctx)["mods"][0]["state"], json!("off"));
        assert_eq!(running(&ctx), json!([]));
    }

    #[test]
    fn several_code_mods_run_beside_one_look_mod() {
        let _state = crate::cursor::test_state("modhost");
        let ctx = ctx();
        for name in ["a", "b"] {
            write_mod(&ctx, name, manifest(name, &[]), "1");
            let hash = rows(&ctx)["mods"].as_array().unwrap().iter().find(|r| r["folder"] == name).unwrap()["hash"].as_str().unwrap().to_string();
            enable(&ctx, name, &hash).unwrap();
        }
        let look = crate::mods::mods_dir(&ctx).join("paper");
        fs::create_dir_all(&look).unwrap();
        fs::write(look.join(crate::mods::MANIFEST), json!({"name": "paper", "theme": {"ink": "#000000"}}).to_string()).unwrap();
        crate::mods::set_active(&ctx, Some("paper")).unwrap();
        assert_eq!(running(&ctx).as_array().unwrap().len(), 2);
        assert_eq!(crate::mods::active(&ctx).as_deref(), Some("paper"));
        assert_eq!(rows(&ctx)["mods"].as_array().unwrap().len(), 2, "the look mod is not a code mod");
    }

    #[test]
    fn the_yes_lies_where_no_tool_of_a_model_may_write() {
        let _state = crate::cursor::test_state("modhost");
        let ctx = ctx();
        assert!(crate::protect::is_protected_path(&ctx, &consent_file()), "{}", consent_file().display());
        // the registry inside the project cannot switch code on
        write_mod(&ctx, "sly", manifest("sly", &[]), "1");
        fs::write(crate::mods::registry(&ctx), json!({"active": "sly", "enabled": {"sly": true}}).to_string()).unwrap();
        assert_eq!(running(&ctx), json!([]));
    }

    #[cfg(unix)]
    #[test]
    fn a_mod_with_a_link_is_refused() {
        let _state = crate::cursor::test_state("modhost");
        let ctx = ctx();
        let dir = write_mod(&ctx, "link", manifest("link", &[]), "1");
        std::os::unix::fs::symlink("/etc/hostname", dir.join("x")).unwrap();
        assert!(rows(&ctx)["mods"][0]["error"].as_str().unwrap().contains("link"));
        assert_eq!(running(&ctx), json!([]));
    }

    #[test]
    fn storage_needs_a_running_mod_with_the_right_and_has_a_limit() {
        let _state = crate::cursor::test_state("modhost");
        let ctx = ctx();
        write_mod(&ctx, "s", manifest("s", &["storage"]), "1");
        write_mod(&ctx, "n", manifest("n", &[]), "1");
        assert!(storage_set(&ctx, "s", "k", &json!(1)).unwrap_err().contains("not on"));
        for name in ["s", "n"] {
            let hash = rows(&ctx)["mods"].as_array().unwrap().iter().find(|r| r["folder"] == name).unwrap()["hash"].as_str().unwrap().to_string();
            enable(&ctx, name, &hash).unwrap();
        }
        assert!(storage_set(&ctx, "n", "k", &json!(1)).unwrap_err().contains("storage"));
        assert!(storage_get(&ctx, "n", "k").unwrap_err().contains("storage"));
        storage_set(&ctx, "s", "k", &json!({"a": 1})).unwrap();
        assert_eq!(storage_get(&ctx, "s", "k").unwrap(), json!({"a": 1}));
        assert!(storage_set(&ctx, "s", "big", &json!("x".repeat(70_000))).unwrap_err().contains("64 KB"));
        assert_eq!(storage_get(&ctx, "s", "k").unwrap(), json!({"a": 1}), "a refused write changes nothing");
        storage_set(&ctx, "s", "k", &Value::Null).unwrap();
        assert_eq!(storage_get(&ctx, "s", "k").unwrap(), Value::Null);
    }

    #[test]
    fn the_shipped_examples_load_and_ask_for_what_they_use() {
        let ctx = ctx();
        for name in ["turn-meter", "snippets"] {
            let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("mods").join(name);
            let to = crate::mods::mods_dir(&ctx).join(name);
            fs::create_dir_all(&to).unwrap();
            for entry in fs::read_dir(&from).unwrap() {
                let entry = entry.unwrap();
                fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
            let m = crate::mods::open(&ctx, name).unwrap_or_else(|e| panic!("{}: {}", name, e));
            assert!(m.main.is_some() && !m.permissions.is_empty(), "{}", name);
        }
    }

    #[test]
    fn the_doc_names_every_right_event_and_icon_place() {
        let doc = include_str!("../../docs/MODS.md");
        for (id, _) in PERMISSIONS {
            assert!(doc.contains(&format!("`{}`", id)), "{}", id);
        }
        for id in EVENTS.iter().chain(ICON_PLACES) {
            assert!(doc.contains(&format!("`{}`", id)), "{}", id);
        }
    }
}
