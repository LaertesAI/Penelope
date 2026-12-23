//! Bug reports for the harness and the Blob `argos` that fixes them.
//!
//! The person writes `/error TEXT` in Penelope Desktop or the terminal, or `penelope error TEXT`. Penelope Desktop
//! also reports its own interface errors (a script error, a failed promise). Every report is one JSON file in
//! `~/.penelope/bugs/`. The runner `argos.sh` (agents/argos, installed with a systemd path unit) wakes when a file
//! appears, lets the Blob `argos` find and fix the cause in its own worktrees of Penelope and Penelope Desktop,
//! runs the tests itself and opens a pull request. The person keeps working meanwhile.
//!
//! States: `watch` (an interface error seen once; it waits for a second sighting), `queued`, `working`, `fixed`
//! (a pull request exists), `no_fix` (cause found, no safe fix), `failed` (the run broke) and `skipped` (hourly limit).
//! Reports from the person are queued at once. An interface error is queued at its second sighting, so a single
//! glitch never starts a model run.
use crate::i18n::{current, pick};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

/// Longest report text that is kept, in characters.
const TEXT_MAX: usize = 4000;
/// Longest context value (a stack, a log tail) that is kept, in characters.
const CONTEXT_MAX: usize = 6000;

/// The folder of the reports.
pub fn dir() -> PathBuf {
    std::env::var("PENELOPE_BUGS_DIR").map(PathBuf::from).unwrap_or_else(|_| crate::platform::home().join(".penelope").join("bugs"))
}

/// The installed runner. Without it the report is stored and waits.
pub fn runner() -> PathBuf {
    crate::platform::home().join(".local").join("share").join("penelope").join("argos").join("argos.sh")
}

pub fn runner_ready() -> bool {
    runner().is_file()
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A short stable key of an error text: numbers, hex ids and paths removed, so the same error with another line
/// number or temp folder is one report.
pub fn signature(text: &str) -> String {
    let mut norm = String::new();
    for word in text.to_lowercase().split_whitespace().take(40) {
        let w: String = word.chars().filter(|c| c.is_alphabetic() || *c == '_' || *c == '.').collect();
        if w.len() >= 2 && !w.contains('/') {
            norm.push_str(&w);
            norm.push(' ');
        }
    }
    // FNV-1a: no extra dependency, stable across runs.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in norm.trim().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn write_atomic(path: &std::path::Path, v: &Value) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    fs::write(&tmp, body).map_err(|e| format!("cannot write {}: {}", tmp.display(), e))?;
    fs::rename(&tmp, path).map_err(|e| format!("cannot write {}: {}", path.display(), e))
}

/// Every stored report, newest first.
pub fn list() -> Vec<Value> {
    let mut out: Vec<Value> = fs::read_dir(dir())
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
                .filter_map(|e| fs::read_to_string(e.path()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()))
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| b["t"].as_u64().unwrap_or(0).cmp(&a["t"].as_u64().unwrap_or(0)));
    out
}

pub fn get(id: &str) -> Option<Value> {
    let clean: String = id.trim().trim_start_matches('#').chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    if clean.is_empty() {
        return None;
    }
    fs::read_to_string(dir().join(format!("{}.json", clean))).ok().and_then(|t| serde_json::from_str(&t).ok())
}

/// Stores one report and returns it. `source` is `person` or `auto`. `context` is free JSON (the view, the session,
/// a stack); strings in it are masked like every outgoing text and clipped. A report whose signature matches an
/// open one (`watch`, `queued`, `working`) is that report: its count goes up, and an interface error in `watch`
/// moves to `queued` at its second sighting.
pub fn report(text: &str, source: &str, context: &Value) -> Result<Value, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(pick(current(), "Describe the bug: /error WHAT HAPPENED", "Beschreibe den Fehler: /error WAS PASSIERT IST", "Describe el error: /error QUÉ HA PASADO").to_string());
    }
    let source = if source == "auto" { "auto" } else { "person" };
    let text = clip(&crate::privacy::mask(text).0, TEXT_MAX);
    let mut ctx_clean = json!({});
    if let Some(map) = context.as_object() {
        for (k, v) in map {
            let val = match v {
                Value::String(s) => json!(clip(&crate::privacy::mask(s).0, CONTEXT_MAX)),
                other => json!(clip(&crate::privacy::mask(&other.to_string()).0, CONTEXT_MAX)),
            };
            ctx_clean[k.as_str()] = val;
        }
    }
    let folder = dir();
    fs::create_dir_all(&folder).map_err(|e| format!("cannot create {}: {}", folder.display(), e))?;
    let sig = signature(&text);
    if let Some(mut open) = list().into_iter().find(|r| {
        r["signature"] == json!(sig) && matches!(r["state"].as_str(), Some("watch" | "queued" | "working"))
    }) {
        let seen = open["seen"].as_u64().unwrap_or(1) + 1;
        open["seen"] = json!(seen);
        open["last_seen"] = json!(now());
        if open["state"] == "watch" {
            open["state"] = json!("queued");
        }
        let id = open["id"].as_str().unwrap_or("").to_string();
        write_atomic(&folder.join(format!("{}.json", id)), &open)?;
        return Ok(open);
    }
    let t = now();
    let id = format!("{}-{}", t, &sig[..6]);
    let state = if source == "auto" { "watch" } else { "queued" };
    let entry = json!({
        "id": id, "t": t, "last_seen": t, "seen": 1, "source": source, "text": text, "context": ctx_clean,
        "signature": sig, "state": state, "prs": [], "summary": "",
    });
    write_atomic(&folder.join(format!("{}.json", id)), &entry)?;
    Ok(entry)
}

/// One line for the chat after a report.
pub fn receipt(entry: &Value) -> String {
    let id = entry["id"].as_str().unwrap_or("?");
    let lang = current();
    match entry["state"].as_str() {
        Some("watch") => pick(
            lang,
            format!("Bug #{} noted. Argos repairs it when it shows up a second time.", id),
            format!("Fehler #{} notiert. Beim zweiten Auftreten repariert ihn Argos.", id),
            format!("Error #{} anotado. Argos lo repara cuando aparezca por segunda vez.", id),
        ),
        Some("working") => {
            let seen = entry["seen"].as_u64().unwrap_or(1);
            pick(
                lang,
                format!("Argos already works on bug #{} (reported {}×).", id, seen),
                format!("Fehler #{} ist schon bei Argos in Arbeit ({}× gemeldet).", id, seen),
                format!("Argos ya trabaja en el error #{} (notificado {}×).", id, seen),
            )
        }
        _ if !runner_ready() => pick(
            lang,
            format!("Bug #{} stored. Argos is not set up yet: run agents/argos/install.sh in the Penelope repo.", id),
            format!("Fehler #{} gespeichert. Argos ist noch nicht eingerichtet: agents/argos/install.sh im Penelope-Repo ausführen.", id),
            format!("Error #{} guardado. Argos aún no está configurado: ejecuta agents/argos/install.sh en el repositorio de Penelope.", id),
        ),
        _ => pick(
            lang,
            format!("Bug #{} given to Argos. It looks for the cause in worktrees of its own and opens a PR, you can keep working.", id),
            format!("Fehler #{} an Argos gegeben. Er sucht die Ursache in eigenen Worktrees und öffnet einen PR, du kannst weiterarbeiten.", id),
            format!("Error #{} entregado a Argos. Busca la causa en sus propios worktrees y abre un PR; puedes seguir trabajando.", id),
        ),
    }
}

/// The reports as a short text list for `/error` without text and `penelope error list`.
pub fn list_text(limit: usize) -> String {
    let all = list();
    let lang = current();
    if all.is_empty() {
        return pick(lang, "No bug reports. /error TEXT files one.", "Keine Fehlermeldungen. /error TEXT meldet einen.", "No hay informes de errores. /error TEXTO envía uno.").to_string();
    }
    let word = |s: &str| match s {
        "watch" => pick(lang, "watched", "beobachtet", "en observación"),
        "queued" => pick(lang, "waiting", "wartet", "en espera"),
        "working" => pick(lang, "in progress", "in Arbeit", "en curso"),
        "fixed" => pick(lang, "PR open", "PR offen", "PR abierto"),
        "no_fix" => pick(lang, "no safe fix", "kein sicherer Fix", "sin arreglo seguro"),
        "failed" => pick(lang, "failed", "gescheitert", "fallido"),
        "skipped" => pick(lang, "hourly limit", "Stundenlimit", "límite por hora"),
        _ => "?",
    };
    let mut out = String::new();
    for r in all.iter().take(limit) {
        let text: String = r["text"].as_str().unwrap_or("").replace('\n', " ").chars().take(80).collect();
        let pr = r["prs"].as_array().and_then(|a| a.first()).and_then(|v| v.as_str()).map(|u| format!("  {}", u)).unwrap_or_default();
        out.push_str(&format!("#{}  {}  {}{}\n", r["id"].as_str().unwrap_or("?"), word(r["state"].as_str().unwrap_or("")), text, pr));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV: Mutex<()> = Mutex::new(());

    fn with_dir<T>(f: impl FnOnce() -> T) -> T {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let d = std::env::temp_dir().join(format!("penelope-bugs-{}-{}", std::process::id(), now()));
        let _ = fs::remove_dir_all(&d);
        std::env::set_var("PENELOPE_BUGS_DIR", &d);
        let out = f();
        std::env::remove_var("PENELOPE_BUGS_DIR");
        let _ = fs::remove_dir_all(&d);
        out
    }

    #[test]
    fn a_person_report_is_queued_at_once_and_an_empty_one_is_refused() {
        with_dir(|| {
            assert!(report("  ", "person", &json!({})).is_err());
            let r = report("Der Senden-Knopf reagiert nicht", "person", &json!({"view": "blobs"})).unwrap();
            assert_eq!(r["state"], "queued");
            assert_eq!(r["context"]["view"], "blobs");
            assert_eq!(list().len(), 1);
            assert!(get(r["id"].as_str().unwrap()).is_some());
        });
    }

    #[test]
    fn an_interface_error_waits_for_its_second_sighting_and_stays_one_report() {
        with_dir(|| {
            let a = report("TypeError: x is undefined at agent-dash.js:120", "auto", &json!({})).unwrap();
            assert_eq!(a["state"], "watch");
            let b = report("TypeError: x is undefined at agent-dash.js:431", "auto", &json!({})).unwrap();
            assert_eq!(b["id"], a["id"], "another line number is the same error");
            assert_eq!(b["state"], "queued");
            assert_eq!(b["seen"], 2);
            assert_eq!(list().len(), 1);
        });
    }

    #[test]
    fn a_secret_in_a_report_is_masked() {
        with_dir(|| {
            let key = format!("sk-ant-{}", "a".repeat(40));
            let r = report(&format!("Fehler mit Schlüssel {}", key), "person", &json!({"stack": key.clone()})).unwrap();
            assert!(!r["text"].as_str().unwrap().contains(&key), "{}", r["text"]);
            assert!(!r["context"]["stack"].as_str().unwrap().contains(&key));
        });
    }

    #[test]
    fn the_list_and_the_receipt_follow_the_language() {
        use crate::i18n::{set_test_lang, Lang};
        with_dir(|| {
            assert_eq!(list_text(10), "No bug reports. /error TEXT files one.");
            let r = report("Fork opens the wrong chat", "person", &json!({})).unwrap();
            for (lang, state, noun) in [(Lang::En, "waiting", "Bug #"), (Lang::De, "wartet", "Fehler #"), (Lang::Es, "en espera", "Error #")] {
                set_test_lang(Some(lang));
                let (text, receipt) = (list_text(10), receipt(&r));
                set_test_lang(None);
                assert!(text.contains(state) && text.contains("Fork opens"), "{:?}: {}", lang, text);
                assert!(receipt.starts_with(noun), "{:?}: {}", lang, receipt);
            }
        });
    }
}
