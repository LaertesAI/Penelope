//! The open questions and approvals of one Blob for the phone page, and the answer that comes back.
//!
//! A request is a file `ID.req` in the approval folder whose `origin` is `blob:NAME`. An answer is checked against that
//! file again. An approval is allowed from the web only when the person switched `remote.approve_from_web` on and the
//! page showed the whole request unchanged.

use crate::{agentchat, ask, config::Ctx};
use serde_json::{json, Value};
use std::path::Path;

const MAX_ASKS: usize = 5;
const TEXT_MAX: usize = 600;
const OPTION_MAX: usize = 80;
const PC_ONLY: &str = "Freigeben nur am PC.";
const GONE: &str = "Diese Frage ist nicht mehr offen.";

/// The setting of the person, read from the user configuration only: a project file cannot switch it on.
pub fn approve_from_web() -> bool {
    crate::cloud::user_config().is_some_and(|c| c["remote"]["approve_from_web"] == json!(true))
}

/// One line without secrets and personal data, cut to `limit` characters.
fn line(text: &str, limit: usize) -> String {
    super::blobs::short(text, limit)
}

/// The same for a block with line breaks. The flag is true when the page shows the whole text unchanged.
fn block(text: &str, limit: usize) -> (String, bool) {
    let original = text.trim();
    let hidden = |c: char| {
        (c.is_control() && c != '\n' && c != '\t')
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
    };
    let (masked, _) = crate::privacy::mask(original);
    let (masked, _) = crate::privacy::mask_pii(&masked);
    let whole = masked == original && masked.chars().count() <= limit && !original.chars().any(hidden);
    let shown: String = masked.chars().filter(|c| !hidden(*c)).collect();
    if shown.chars().count() <= limit {
        return (shown, whole);
    }
    let mut cut: String = shown.chars().take(limit - 1).collect();
    cut.push('…');
    (cut, false)
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// The requests of this Blob that still wait, oldest first: id and content.
fn open_requests(dir: &Path, blob: &str) -> Vec<(String, Value)> {
    let origin = format!("blob:{blob}");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut out: Vec<(u128, String, Value)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension()? != "req" {
                return None;
            }
            let id = path.file_stem()?.to_str()?.to_string();
            let id_ok = !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
            if !id_ok || dir.join(format!("{id}.ans")).exists() {
                return None;
            }
            // Ids are PID-NANOS. A request whose process is gone or whose time is over waits for nobody.
            let (pid, nanos) = id.split_once('-').map(|(p, n)| (p.parse().unwrap_or(0), n.parse().unwrap_or(0))).unwrap_or((0u32, 0u128));
            if pid != 0 && !ask::pid_alive(pid) {
                return None;
            }
            let body: Value = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
            if body["origin"].as_str() != Some(origin.as_str()) || body["deadline"].as_u64().is_some_and(|d| d > 0 && d < now) {
                return None;
            }
            Some((nanos, id, body))
        })
        .collect();
    out.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    out.into_iter().map(|(_, id, body)| (id, body)).collect()
}

/// What the page shows for one request and what an answer to it may do.
enum Shape {
    /// A command, a file change or a confirmation. `allow` is what an allow writes; None when only the PC can allow it.
    Approval { text: String, detail: String, allow: Option<&'static str>, deny: &'static str },
    /// One question. `labels` are the options as the request holds them. Several questions of one request come one after
    /// the other: `last` is true for the one whose answer completes the request.
    Question { text: String, detail: String, labels: Vec<String>, free: bool, plain: bool, many: bool, last: bool },
}

/// The answers the page already gave to a request with several questions. They wait in `ID.part` until the last one.
fn given(dir: &Path, id: &str) -> Vec<ask::Answer> {
    let text = std::fs::read_to_string(dir.join(format!("{id}.part"))).unwrap_or_default();
    let count = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["answers"].as_array().map(Vec::len)).unwrap_or(0);
    match ask::parse_reply(&text, count) {
        ask::Reply::Answers(a) => a,
        _ => Vec::new(),
    }
}

/// Removes the first answers of requests that are gone: answered on the PC, closed or timed out.
fn drop_parts(dir: &Path) {
    for path in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "part")) {
        if !path.with_extension("req").exists() || path.with_extension("ans").exists() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The id of the open question on the page: `ID` for the first one, `ID.1` for the second.
fn step_id(id: &str, step: usize) -> String {
    if step == 0 { id.to_string() } else { format!("{id}.{step}") }
}

/// `step` is the number of questions of this request the page already answered.
fn shape(body: &Value, step: usize) -> Shape {
    let kind = body["kind"].as_str().unwrap_or("");
    if kind == "question" {
        return Shape::Question {
            text: line(body["command"].as_str().unwrap_or(""), TEXT_MAX), detail: block(body["diff"].as_str().unwrap_or(""), TEXT_MAX).0,
            labels: strings(&body["options"]), free: true, plain: true, many: false, last: true,
        };
    }
    if kind == "questions" {
        let list = body["questions"].as_array().cloned().unwrap_or_default();
        let open = list.get(step).or(list.first()).cloned().unwrap_or_default();
        let question = open["question"].as_str().unwrap_or_else(|| body["command"].as_str().unwrap_or(""));
        // A confirmation and the permission for scouts grant something. They count as approvals.
        if body["confirm"].as_bool() == Some(true) || list.iter().any(|q| q["header"].as_str() == Some("Scouts")) {
            let (detail, _) = block(question, TEXT_MAX);
            return Shape::Approval { text: line(question, TEXT_MAX), detail, allow: None, deny: "{}" };
        }
        let labels = open["options"].as_array().map(|a| a.iter().filter_map(|o| o["label"].as_str().map(str::to_string)).collect()).unwrap_or_default();
        let free = open["allow_text"].as_bool().or_else(|| open["allowText"].as_bool()).unwrap_or(true);
        let count = if list.len() > 1 { format!("{}/{} · ", step + 1, list.len()) } else { String::new() };
        let many = open["multi_select"].as_bool().unwrap_or(false);
        let mut detail = open["diff"].as_str().unwrap_or("").to_string();
        if many {
            // The page sends one button or words, so several answers come as words.
            detail = format!("Mehrere möglich: Schreib die Antworten mit Komma dazwischen.\n{detail}");
        }
        return Shape::Question {
            text: line(&format!("{count}{question}"), TEXT_MAX), detail: block(&detail, TEXT_MAX).0,
            labels, free, plain: false, many, last: step + 1 >= list.len(),
        };
    }
    let command = body["command"].as_str().unwrap_or("");
    let cwd = body["cwd"].as_str().unwrap_or("");
    let diff = body["diff"].as_str().unwrap_or("");
    let full = match (kind, diff.is_empty()) {
        ("file", false) => format!("{command}\n\n{diff}"),
        _ if cwd.is_empty() => command.to_string(),
        _ => format!("{command}\n\nOrdner: {cwd}"),
    };
    let (detail, whole) = block(&full, TEXT_MAX);
    let known = matches!(kind, "command" | "file" | "human") && !command.trim().is_empty();
    Shape::Approval {
        text: line(command.lines().next().unwrap_or("Freigabe"), TEXT_MAX),
        detail,
        allow: (known && whole).then_some("yes"),
        deny: "no",
    }
}

/// The open asks of one Blob for the heartbeat: at most five.
pub fn list(ctx: &Ctx, approvals: Option<&Path>, blob: &str, may_approve: bool) -> Vec<Value> {
    if let Some(dir) = approvals {
        drop_parts(dir);
    }
    let mut out: Vec<Value> = approvals
        .map(|dir| open_requests(dir, blob))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(id, body)| {
            let at = id.split_once('-').and_then(|(_, n)| n.parse::<u128>().ok()).map(|n| (n / 1_000_000_000) as u64).unwrap_or(0);
            let step = approvals.map(|dir| given(dir, &id).len()).unwrap_or(0);
            let ask = match shape(&body, step) {
                Shape::Approval { text, detail, allow, .. } => {
                    let approve = may_approve && allow.is_some();
                    let options = if approve { json!(["allow_once", "deny"]) } else { json!([]) };
                    json!({"id": id, "kind": "approval", "text": text, "detail": detail, "options": options, "approve": approve, "at": at})
                }
                Shape::Question { text, detail, labels, .. } => {
                    let options: Vec<String> = labels.iter().take(6).map(|l| line(l, OPTION_MAX)).collect();
                    json!({"id": step_id(&id, step), "kind": "question", "text": text, "detail": detail, "options": options, "at": at})
                }
            };
            (!ask["text"].as_str().unwrap_or("").is_empty()).then_some(ask)
        })
        .take(MAX_ASKS)
        .collect();
    if let Some(wait) = waiting(ctx, blob) {
        out.truncate(MAX_ASKS - 1);
        let reason = wait["reason"].as_str().filter(|r| !r.is_empty()).unwrap_or("Der Blob wartet auf dich.");
        out.push(json!({"id": human_id(&wait), "kind": "human", "text": line(reason, TEXT_MAX),
                        "detail": line(wait["origin"].as_str().unwrap_or(""), TEXT_MAX), "options": [], "at": wait["since"]}));
    }
    out
}

fn waiting(ctx: &Ctx, blob: &str) -> Option<Value> {
    agentchat::waiting_for_human(ctx).into_iter().find(|w| w["name"].as_str() == Some(blob))
}

fn human_id(wait: &Value) -> String {
    let since = &wait["since"];
    let digits: String = since.as_str().map(str::to_string).unwrap_or_else(|| since.to_string()).chars().filter(char::is_ascii_alphanumeric).collect();
    format!("human-{digits}")
}

/// The answer the page sent: `{"ask_id","choice","text"}`.
pub struct Reply {
    pub ask_id: String,
    pub choice: String,
    pub text: String,
}

pub fn parse(command_text: &str) -> Result<Reply, String> {
    let v: Value = serde_json::from_str(command_text).map_err(|_| "Die Antwort ist nicht lesbar.".to_string())?;
    let field = |k: &str| v[k].as_str().unwrap_or("").trim().to_string();
    let reply = Reply { ask_id: field("ask_id"), choice: field("choice"), text: field("text") };
    if reply.ask_id.is_empty() {
        return Err("Die Antwort ist nicht lesbar.".to_string());
    }
    Ok(reply)
}

/// True when the reply ends the wait of a Blob for a person. The caller then sends the resume message.
pub fn is_resume(ctx: &Ctx, blob: &str, reply: &Reply) -> Result<bool, String> {
    if !reply.ask_id.starts_with("human-") {
        return Ok(false);
    }
    match waiting(ctx, blob) {
        Some(w) if human_id(&w) == reply.ask_id && reply.choice == "resume" => Ok(true),
        _ => Err(GONE.to_string()),
    }
}

/// Answers one waiting request of this Blob. Everything is read again from the request file.
pub fn answer(ctx: &Ctx, approvals: &Path, blob: &str, reply: &Reply, may_approve: bool) -> Result<String, String> {
    // An answer to a question that is no longer the open one finds nothing: its id names the step.
    let (id, body, mut before) = open_requests(approvals, blob).into_iter().map(|(id, body)| { let g = given(approvals, &id); (id, body, g) })
        .find(|(id, _, given)| step_id(id, given.len()) == reply.ask_id).ok_or(GONE)?;
    let (content, done) = match shape(&body, before.len()) {
        Shape::Approval { allow, deny, .. } => match reply.choice.as_str() {
            "deny" => (deny.to_string(), "Abgelehnt."),
            "allow_once" => match allow {
                Some(yes) if may_approve => (yes.to_string(), "Einmal freigegeben."),
                _ => return Err(PC_ONLY.to_string()),
            },
            _ => return Err("Diese Auswahl gibt es nicht.".to_string()),
        },
        Shape::Question { labels, free, plain, many, last, .. } => {
            let find = |words: &str| labels.iter().find(|l| line(l, OPTION_MAX).eq_ignore_ascii_case(words.trim())).cloned();
            let several: Option<Vec<String>> = many.then(|| reply.text.split(',').map(find).collect()).flatten();
            let (label, text) = if !reply.choice.is_empty() {
                let label = labels.iter().find(|l| line(l, OPTION_MAX) == reply.choice).cloned();
                (vec![label.ok_or("Diese Auswahl gibt es nicht.")?], None)
            } else if let Some(all) = several {
                (all, None)
            } else {
                if !free || reply.text.is_empty() {
                    return Err("Wähle eine der Antworten.".to_string());
                }
                // Words from the web pass the same rules as a message of the person.
                if let Some(why) = crate::policy::refuse_turn(ctx, &reply.text) {
                    return Err(why);
                }
                (Vec::new(), Some(crate::tools::guard(ctx, &reply.text)))
            };
            let content = if plain {
                label.into_iter().next().or(text).unwrap_or_default()
            } else {
                before.push(ask::Answer { labels: label, text, closed: false });
                ask::answers_file(&before)
            };
            if !last {
                crate::fslock::write_atomic(&approvals.join(format!("{id}.part")), content.as_bytes()).map_err(|e| format!("Die Antwort lässt sich nicht speichern: {e}"))?;
                return Ok("Antwort übergeben.".to_string());
            }
            (content, "Antwort übergeben.")
        }
    };
    write_once(approvals, &id, &content)?;
    let _ = std::fs::remove_file(approvals.join(format!("{id}.part")));
    Ok(done.to_string())
}

/// Writes `ID.ans` unless it exists: the first answer counts, from the PC or from the web.
fn write_once(dir: &Path, id: &str, content: &str) -> Result<(), String> {
    let ans = dir.join(format!("{id}.ans"));
    let tmp = dir.join(format!("{id}.ans.tmp.web.{}", std::process::id()));
    std::fs::write(&tmp, content).map_err(|e| format!("Die Antwort lässt sich nicht speichern: {e}"))?;
    let linked = std::fs::hard_link(&tmp, &ans).or_else(|e| {
        // A file system without hard links: rename, after one more look.
        if e.kind() == std::io::ErrorKind::AlreadyExists || ans.exists() { Err(e) } else { std::fs::rename(&tmp, &ans) }
    });
    let _ = std::fs::remove_file(&tmp);
    linked.map_err(|_| GONE.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(tag: &str) -> (Ctx, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-asks-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let approvals = dir.join("approvals");
        std::fs::create_dir_all(&approvals).unwrap();
        (crate::config::load(&dir.join(".penelope")), approvals)
    }

    fn put(dir: &Path, n: u32, body: Value) -> String {
        let id = format!("{}-{}", std::process::id(), 1_700_000_000_000_000_000u128 + n as u128);
        std::fs::write(dir.join(format!("{id}.req")), body.to_string()).unwrap();
        id
    }

    fn command(text: &str, origin: &str) -> Value {
        json!({"kind": "command", "command": text, "cwd": "", "diff": "", "origin": origin})
    }

    fn reply(id: &str, choice: &str, text: &str) -> Reply {
        parse(&json!({"ask_id": id, "choice": choice, "text": text}).to_string()).unwrap()
    }

    fn written(dir: &Path, id: &str) -> Option<String> {
        std::fs::read_to_string(dir.join(format!("{id}.ans"))).ok()
    }

    #[test]
    fn only_the_requests_of_the_blob_are_listed_and_without_the_setting_they_carry_no_options() {
        let (ctx, dir) = project("list");
        let mine = put(&dir, 1, command("cargo test", "blob:kai"));
        put(&dir, 2, command("ls", "blob:lea"));
        put(&dir, 3, command("ls", ""));
        let off = list(&ctx, Some(&dir), "kai", false);
        assert_eq!(off.len(), 1);
        assert_eq!(off[0]["id"], json!(mine));
        assert_eq!(off[0]["kind"], json!("approval"));
        assert_eq!(off[0]["options"], json!([]));
        assert_eq!(off[0]["approve"], json!(false));
        assert_eq!(off[0]["detail"], json!("cargo test"));
        let on = list(&ctx, Some(&dir), "kai", true);
        assert_eq!(on[0]["options"], json!(["allow_once", "deny"]));
    }

    #[test]
    fn allow_needs_the_setting_deny_does_not_and_the_first_answer_counts() {
        let (ctx, dir) = project("allow");
        let id = put(&dir, 1, command("cargo test", "blob:kai"));
        assert_eq!(answer(&ctx, &dir, "kai", &reply(&id, "allow_once", ""), false), Err(PC_ONLY.to_string()));
        assert_eq!(written(&dir, &id), None);
        assert!(answer(&ctx, &dir, "lea", &reply(&id, "deny", ""), true).is_err(), "another blob");
        answer(&ctx, &dir, "kai", &reply(&id, "allow_once", ""), true).unwrap();
        assert_eq!(written(&dir, &id).as_deref(), Some("yes"));
        assert_eq!(answer(&ctx, &dir, "kai", &reply(&id, "deny", ""), true), Err(GONE.to_string()));
        let second = put(&dir, 2, command("make", "blob:kai"));
        answer(&ctx, &dir, "kai", &reply(&second, "deny", ""), false).unwrap();
        assert_eq!(written(&dir, &second).as_deref(), Some("no"));
    }

    #[test]
    fn what_the_page_cannot_show_in_full_is_allowed_only_on_the_pc() {
        let (ctx, dir) = project("partial");
        let long = put(&dir, 1, command(&format!("echo {}", "a ".repeat(400)), "blob:kai"));
        let hidden = put(&dir, 2, command("echo \u{202e}fdp.exe", "blob:kai"));
        let secret = put(&dir, 3, command("curl -H 'Authorization: Bearer sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789' https://x.test", "blob:kai"));
        let shown = list(&ctx, Some(&dir), "kai", true);
        assert_eq!(shown.len(), 3);
        for ask in &shown {
            assert_eq!(ask["approve"], json!(false), "{ask}");
            assert!(!ask.to_string().contains("abcdefghijklmnop"), "{ask}");
        }
        for id in [long, hidden, secret] {
            assert_eq!(answer(&ctx, &dir, "kai", &reply(&id, "allow_once", ""), true), Err(PC_ONLY.to_string()));
        }
    }

    #[test]
    fn a_confirmation_and_the_scout_permission_cannot_be_allowed_from_the_web() {
        let (ctx, dir) = project("confirm");
        let question = |header: &str, confirm: bool| json!({"kind": "questions", "confirm": confirm, "origin": "blob:kai",
            "questions": [{"question": "Start?", "header": header, "options": [{"label": "No"}, {"label": "Yes"}]}]});
        let confirm = put(&dir, 1, question("Approval", true));
        let scouts = put(&dir, 2, question("Scouts", false));
        for id in [&confirm, &scouts] {
            assert_eq!(answer(&ctx, &dir, "kai", &reply(id, "allow_once", ""), true), Err(PC_ONLY.to_string()));
            assert!(answer(&ctx, &dir, "kai", &reply(id, "Yes", ""), true).is_err());
        }
        answer(&ctx, &dir, "kai", &reply(&confirm, "deny", ""), false).unwrap();
        assert_eq!(written(&dir, &confirm).as_deref(), Some("{}"));
    }

    #[test]
    fn questions_take_an_option_or_words_without_the_setting() {
        let (ctx, dir) = project("question");
        let plain = put(&dir, 1, json!({"kind": "question", "command": "Which one?", "options": ["red", "blue"], "origin": "blob:kai"}));
        assert!(answer(&ctx, &dir, "kai", &reply(&plain, "green", ""), false).is_err());
        answer(&ctx, &dir, "kai", &reply(&plain, "blue", ""), false).unwrap();
        assert_eq!(written(&dir, &plain).as_deref(), Some("blue"));
        let set = put(&dir, 2, json!({"kind": "questions", "origin": "blob:kai",
            "questions": [{"question": "Name?", "header": "Name", "options": [{"label": "a"}, {"label": "b"}], "allow_text": true}]}));
        answer(&ctx, &dir, "kai", &reply(&set, "", "call it loom"), false).unwrap();
        let v: Value = serde_json::from_str(&written(&dir, &set).unwrap()).unwrap();
        assert_eq!(v["answers"][0]["text"], json!("call it loom"));
    }

    #[test]
    fn several_questions_come_one_after_the_other() {
        let (ctx, dir) = project("several");
        let q = |text: &str| json!({"question": text, "header": "H", "options": [{"label": "a"}, {"label": "b"}], "diff": "why"});
        let id = put(&dir, 1, json!({"kind": "questions", "origin": "blob:kai", "questions": [q("Which base?"), q("Which name?"), q("Which day?")]}));
        let open = |n: usize| { let l = list(&ctx, Some(&dir), "kai", false); assert_eq!(l.len(), 1); assert_eq!(l[0]["options"], json!(["a", "b"]), "{n}"); l[0].clone() };
        let first = open(1);
        assert_eq!((first["id"].as_str(), first["text"].as_str(), first["detail"].as_str()), (Some(id.as_str()), Some("1/3 · Which base?"), Some("why")));
        answer(&ctx, &dir, "kai", &reply(&id, "b", ""), false).unwrap();
        assert_eq!(answer(&ctx, &dir, "kai", &reply(&id, "a", ""), false), Err(GONE.to_string()), "the first question is answered");
        let second = open(2);
        assert_eq!(second["text"], json!("2/3 · Which name?"));
        answer(&ctx, &dir, "kai", &reply(second["id"].as_str().unwrap(), "", "loom"), false).unwrap();
        assert_eq!(written(&dir, &id), None, "the asker gets all answers at once");
        answer(&ctx, &dir, "kai", &reply(open(3)["id"].as_str().unwrap(), "a", ""), false).unwrap();
        let v: Value = serde_json::from_str(&written(&dir, &id).unwrap()).unwrap();
        assert_eq!((&v["answers"][0]["labels"], &v["answers"][1]["text"], &v["answers"][2]["labels"]), (&json!(["b"]), &json!("loom"), &json!(["a"])));
        assert!(list(&ctx, Some(&dir), "kai", false).is_empty() && !dir.join(format!("{id}.part")).exists());
        // several answers to one question come as words with commas, and an answer on the PC drops what the page had
        let mut many = q("Which targets?");
        many["multi_select"] = json!(true);
        let id = put(&dir, 2, json!({"kind": "questions", "origin": "blob:kai", "questions": [many, q("Which name?")]}));
        assert!(list(&ctx, Some(&dir), "kai", false)[0]["detail"].as_str().unwrap().starts_with("Mehrere möglich"));
        answer(&ctx, &dir, "kai", &reply(&id, "", "A, b"), false).unwrap();
        let part = dir.join(format!("{id}.part"));
        assert!(std::fs::read_to_string(&part).unwrap().contains(r#""labels":["a","b"]"#));
        std::fs::write(dir.join(format!("{id}.ans")), "{}").unwrap();
        assert!(list(&ctx, Some(&dir), "kai", false).is_empty() && !part.exists());
    }

    #[test]
    fn a_wait_for_the_person_is_an_ask_and_resume_names_it() {
        let (ctx, _) = project("human");
        agentchat::activity(&ctx, "kai", "waiting_for_human", "WAITING_FOR_HUMAN: reason=Sign in origin=https://x.test/login");
        let spec = crate::agents::Spec { name: "kai".into(), role: "worker".into(), ..Default::default() };
        crate::agents::save(&ctx, &spec).unwrap();
        let asks = list(&ctx, None, "kai", false);
        assert_eq!(asks[0]["kind"], json!("human"));
        assert_eq!(asks[0]["text"], json!("Sign in"));
        let id = asks[0]["id"].as_str().unwrap().to_string();
        assert_eq!(is_resume(&ctx, "kai", &reply(&id, "resume", "")), Ok(true));
        assert!(is_resume(&ctx, "kai", &reply("human-1", "resume", "")).is_err());
        assert_eq!(is_resume(&ctx, "kai", &reply("1-2", "deny", "")), Ok(false));
    }
}
