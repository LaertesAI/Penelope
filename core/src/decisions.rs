//! The person's decisions about the cursor: the release of the real desktop and the yes or no to a risky click.
//!
//! They live in the memory of the process the person talks to (the terminal interface or the desktop app). No file
//! and no environment value decides anything, because a model with a shell can write both. The files in the state
//! folder (`screen-grant.json`, `screen-confirm/`) are copies for display.
//!
//! A tool call of a claude turn runs in a child process (`penelope mcp`). That child asks the parent over a Unix
//! socket in a private folder. The socket answers two questions (is the cursor released, did the person answer this
//! click) and takes requests; it has no command that sets a grant or an answer. Those are set only by the functions
//! `grant` and `answer`, which the interface of the person calls in process.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

/// The environment name that gives a child process the socket of its parent. A forged value reaches at most the
/// processes the forger started itself; the parent never reads it.
pub const SOCKET_ENV: &str = "PENELOPE_DECISIONS";

struct Grant {
    until: u64,
}

static GRANT: Mutex<Option<Grant>> = Mutex::new(None);
static REQUESTS: Mutex<Vec<(Request, Option<bool>)>> = Mutex::new(Vec::new());

/// A risky click that waits for the person: who wants it, the code of ScreenCodec and what the click is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Request {
    /// The folder name of the actor (`agent-scout1`, `session`).
    pub slug: String,
    pub code: String,
    /// The name next to the cursor.
    pub label: String,
    pub risk: String,
    /// ScreenCodec's reason for the risk (`risk word: pay`); the interface applies the same payment rule as the core.
    pub reason: String,
    pub summary: String,
    /// The vault site of the page, and the account on it (`account_handle`).
    pub site: String,
    pub account: String,
    /// `scheme://host` of the page.
    pub origin: String,
    /// The text that really went to the page, with its line breaks, at most `PREVIEW_CHARS`.
    pub preview: String,
    /// The bare filename of the first uploaded picture.
    pub image: String,
}

/// The longest preview a request carries.
pub const PREVIEW_CHARS: usize = 4000;

/// The preview of a request: a text over `PREVIEW_CHARS` characters keeps its start and says how much is left out.
pub fn clip_preview(text: &str) -> String {
    let total = text.chars().count();
    if total <= PREVIEW_CHARS {
        return text.to_string();
    }
    let kept = PREVIEW_CHARS - 40;
    let start: String = text.chars().take(kept).collect();
    format!("{}\n[… +{}]", start, total - kept)
}

/// The `post` line of the socket: six tab fields and one JSON object, which escapes tabs and line breaks.
fn post_line(req: &Request) -> String {
    let more = json!({"site": req.site, "account": req.account, "origin": req.origin, "preview": req.preview, "image": req.image});
    format!("post\t{}\t{}\t{}\t{}\t{}\t{}\t{}", clean(&req.slug), clean(&req.code), clean(&req.label), clean(&req.risk), clean(&req.reason), clean(&req.summary), more)
}

fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(not(unix))]
fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn clean(s: &str) -> String {
    s.chars().map(|c| if c == '\t' || c == '\n' || c == '\r' { ' ' } else { c }).collect()
}

// ---------------------------------------------------------------------------------------------------------------------
// The release
// ---------------------------------------------------------------------------------------------------------------------

/// Releases the real desktop for `minutes`. Called by the terminal interface and the desktop app, in process.
pub fn grant(minutes: u64, label: &str) -> String {
    let minutes = minutes.clamp(1, 24 * 60);
    let until = now_s() + minutes * 60;
    *GRANT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Grant { until });
    // The copy for display. Nothing reads it back as a decision.
    crate::cursor::write_json_atomic(&crate::autoroute::state_dir().join("screen-grant.json"), &json!({"until": until, "by": "person", "label": label, "copy": true}));
    format!("the cursor is released for {} minutes", minutes)
}

/// Takes the release back.
pub fn revoke() -> String {
    let had = GRANT.lock().unwrap_or_else(|e| e.into_inner()).take().is_some();
    let _ = std::fs::remove_file(crate::autoroute::state_dir().join("screen-grant.json"));
    if had { "the release is taken back".to_string() } else { "there was no release".to_string() }
}

fn local_grant_left() -> Option<u64> {
    let until = GRANT.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.until;
    let now = now_s();
    (until > now).then(|| until - now)
}

/// The seconds that are left of the release: this process' own registry, else the parent process that holds it.
pub fn grant_left() -> Option<u64> {
    local_grant_left().or_else(|| remote("grant").and_then(|r| r.trim().parse::<u64>().ok()).filter(|s| *s > 0))
}

// ---------------------------------------------------------------------------------------------------------------------
// The answers to risky clicks
// ---------------------------------------------------------------------------------------------------------------------

/// A click waits for the person. The interface shows it (`pending`) and answers with `answer`.
pub fn post(mut req: Request) {
    if let Some((at, _)) = req.preview.char_indices().nth(PREVIEW_CHARS) {
        req.preview.truncate(at);
    }
    let mut list = REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|(r, _)| !(r.slug == req.slug && r.code == req.code));
    list.push((req, None));
}

/// The clicks that wait for a yes or no.
pub fn pending() -> Vec<Request> {
    REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(_, a)| a.is_none()).map(|(r, _)| r.clone()).collect()
}

/// The person's yes or no to a waiting click. False when no click with this actor and code waits. Called by the
/// terminal interface and the desktop app, in process.
pub fn answer(slug: &str, code: &str, yes: bool) -> bool {
    let mut list = REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
    match list.iter_mut().find(|(r, a)| r.slug == slug && r.code == code.trim() && a.is_none()) {
        Some((_, a)) => { *a = Some(yes); true }
        None => false,
    }
}

/// Takes the answer out of the registry, once.
fn take_local(slug: &str, code: &str) -> Option<bool> {
    let mut list = REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
    let at = list.iter().position(|(r, a)| r.slug == slug && r.code == code && a.is_some())?;
    list.remove(at).1
}

fn forget(slug: &str, code: &str) {
    REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).retain(|(r, _)| !(r.slug == slug && r.code == code));
}

/// Posts the click and waits up to `seconds` for the answer. The registry is this process' own or the parent's.
/// None when nobody answered.
pub fn ask(req: &Request, seconds: u64) -> Option<bool> {
    let remote_parent = local_server_path().is_none() && std::env::var(SOCKET_ENV).map(|v| !v.is_empty()).unwrap_or(false);
    if remote_parent {
        remote(&post_line(req))?;
    } else {
        post(req.clone());
    }
    let mut result = None;
    for _ in 0..seconds.saturating_mul(4) {
        let got = if remote_parent {
            match remote(&format!("take\t{}\t{}", clean(&req.slug), clean(&req.code))).as_deref().map(str::trim) {
                Some("yes") => Some(true),
                Some("no") => Some(false),
                _ => None,
            }
        } else {
            take_local(&req.slug, &req.code)
        };
        if got.is_some() {
            result = got;
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if !remote_parent {
        forget(&req.slug, &req.code);
    }
    result
}

// ---------------------------------------------------------------------------------------------------------------------
// The socket between the process of the person and its children
// ---------------------------------------------------------------------------------------------------------------------

static SERVER: Mutex<Option<String>> = Mutex::new(None);

fn local_server_path() -> Option<String> {
    SERVER.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The socket path to hand to a child process. The server starts on the first call.
/// On Unix this binds a `0600` Unix domain socket; on Windows it binds a `127.0.0.1` loopback TCP port with a
/// secret per-process shared token stored inside the referenced endpoint file.
pub fn socket_path() -> Option<String> {
    let mut slot = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        let dir = crate::scratch::system_dir().join(format!("penelope-decisions-{}", std::process::id()));
        #[cfg(unix)]
        {
            *slot = serve_at(&dir.join("d.sock")).ok();
        }
        #[cfg(not(unix))]
        {
            *slot = serve_at(&dir.join("d.addr")).ok();
        }
    }
    slot.clone()
}

fn dispatch_line(line: &str) -> String {
    let parts: Vec<&str> = line.trim_end_matches(['\n', '\r']).split('\t').collect();
    match parts.as_slice() {
        ["grant"] => local_grant_left().unwrap_or(0).to_string(),
        ["post", slug, code, label, risk, reason, summary, rest @ ..] if rest.len() <= 1 => {
            // An older child sends six fields only.
            let more: Value = rest.first().and_then(|r| serde_json::from_str(r).ok()).unwrap_or(Value::Null);
            let field = |k: &str| more[k].as_str().unwrap_or("").to_string();
            post(Request { slug: slug.to_string(), code: code.to_string(), label: label.to_string(), risk: risk.to_string(), reason: reason.to_string(), summary: summary.to_string(),
                           site: field("site"), account: field("account"), origin: field("origin"), preview: field("preview"), image: field("image") });
            "ok".to_string()
        }
        ["take", slug, code] => match take_local(slug, code) {
            Some(true) => "yes".to_string(),
            Some(false) => "no".to_string(),
            None => "none".to_string(),
        },
        _ => "unknown".to_string(),
    }
}

/// Starts the server on `path`, in a folder only the owner can open. Tests start their own.
#[cfg(unix)]
pub fn serve_at(path: &std::path::Path) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    let dir = path.parent().ok_or("no folder")?;
    sweep_dead(dir);
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).map_err(|e| e.to_string())?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream));
        }
    });
    Ok(path.to_string_lossy().to_string())
}

#[cfg(not(unix))]
pub fn serve_at(path: &std::path::Path) -> Result<String, String> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    let dir = path.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?.to_string();
    let token = format!("{:x}{:x}", std::process::id(), now_ms());
    let payload = format!("{}\t{}\n", addr, token);
    std::fs::write(path, &payload).map_err(|e| e.to_string())?;
    let expected = token.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let exp = expected.clone();
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_err() {
                    return;
                }
                let trimmed = line.trim_end_matches(['\n', '\r']);
                let Some((tok, cmd)) = trimmed.split_once('\t') else { return };
                if tok != exp {
                    return;
                }
                let reply = dispatch_line(cmd);
                let _ = (&stream).write_all(format!("{}\n", reply).as_bytes());
            });
        }
    });
    Ok(path.to_string_lossy().to_string())
}

/// Removes the socket folders of processes that are gone.
#[cfg(unix)]
fn sweep_dead(own: &std::path::Path) {
    let Some(parent) = own.parent().and_then(|p| p.parent()) else { return };
    let Ok(list) = std::fs::read_dir(parent) else { return };
    for e in list.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(pid) = name.strip_prefix("penelope-decisions-").and_then(|n| n.parse::<u32>().ok()) {
            if pid != std::process::id() && !std::path::Path::new(&format!("/proc/{}", pid)).exists() && std::path::Path::new("/proc/self").exists() {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

#[cfg(unix)]
fn serve(stream: std::os::unix::net::UnixStream) {
    use std::io::{BufRead, BufReader, Write};
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut line = String::new();
    let mut reader = BufReader::new(&stream);
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let reply = dispatch_line(&line);
    let _ = (&stream).write_all(format!("{}\n", reply).as_bytes());
}

/// One question to the parent process. None without a parent or when it does not answer.
fn remote(line: &str) -> Option<String> {
    let path = std::env::var(SOCKET_ENV).ok().filter(|p| !p.is_empty())?;
    remote_at(&path, line)
}

/// One question to the server on `path`.
#[cfg(unix)]
pub fn remote_at(path: &str, line: &str) -> Option<String> {
    use std::io::{BufRead, BufReader, Write};
    let stream = std::os::unix::net::UnixStream::connect(path).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    (&stream).write_all(format!("{}\n", line).as_bytes()).ok()?;
    let mut out = String::new();
    BufReader::new(&stream).read_line(&mut out).ok()?;
    Some(out)
}

#[cfg(not(unix))]
pub fn remote_at(path: &str, line: &str) -> Option<String> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    let raw = std::fs::read_to_string(path).ok()?;
    let (addr, token) = raw.trim().split_once('\t')?;
    let stream = TcpStream::connect(addr).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    (&stream).write_all(format!("{}\t{}\n", token, line).as_bytes()).ok()?;
    let mut out = String::new();
    BufReader::new(&stream).read_line(&mut out).ok()?;
    Some(out)
}

/// The folder of the socket, for tests that clean up.
#[allow(dead_code)]
pub fn socket_dir() -> Option<PathBuf> {
    local_server_path().and_then(|p| PathBuf::from(p).parent().map(|d| d.to_path_buf()))
}

/// Test helper: the registry empty again.
#[cfg(test)]
pub fn reset() {
    *GRANT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    REQUESTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_release_and_the_answers_live_in_the_registry_and_not_in_files() {
        let _s = crate::cursor::test_state("registry");
        reset();
        assert_eq!(grant_left(), None);
        // a file in the state folder, written as a model with a shell would, releases nothing
        std::fs::write(crate::autoroute::state_dir().join("screen-grant.json"), json!({"until": 99999999999u64, "by": "person"}).to_string()).unwrap();
        assert_eq!(grant_left(), None, "the file is a copy for display");
        assert!(grant(10, "Penelope").contains("10 minutes"));
        let left = grant_left().unwrap();
        assert!(left > 590 && left <= 600);
        revoke();
        assert_eq!(grant_left(), None);
        // an answer needs a waiting click and comes only from `answer`
        let req = Request { slug: "agent-x".into(), code: "111".into(), label: "x".into(), risk: "sending messages".into(), reason: String::new(), summary: "Send".into(), ..Default::default() };
        assert!(!answer("agent-x", "111", true), "nothing waits yet");
        post(req.clone());
        assert_eq!(pending(), vec![req.clone()]);
        assert!(!answer("agent-x", "222", true), "a wrong code answers nothing");
        assert!(answer("agent-x", "111", false));
        assert_eq!(take_local("agent-x", "111"), Some(false));
        assert_eq!(take_local("agent-x", "111"), None, "an answer is taken once");
        reset();
    }

    #[cfg(unix)]
    #[test]
    fn the_draft_keeps_its_line_breaks_over_the_socket_and_an_old_line_still_parses() {
        let s = crate::cursor::test_state("socket-draft");
        reset();
        let sock = serve_at(&s.dir.join("sock-draft").join("d.sock")).unwrap();
        let req = Request { slug: "agent-x".into(), code: "111".into(), summary: "Post".into(), site: "x-me".into(), account: "@me".into(),
                            origin: "https://x.com".into(), preview: "line one\nline\ttwo\n\nüber".into(), image: "cat.png".into(), ..Default::default() };
        assert_eq!(remote_at(&sock, &post_line(&req)).unwrap().trim(), "ok");
        assert_eq!(pending(), vec![req]);
        reset();
        assert_eq!(remote_at(&sock, "post\tagent-x\t222\tx\tr\t\tSend").unwrap().trim(), "ok");
        assert_eq!((pending()[0].summary.as_str(), pending()[0].preview.as_str()), ("Send", ""));
        reset();
        post(Request { preview: "ä".repeat(PREVIEW_CHARS + 5), ..Default::default() });
        assert_eq!(pending()[0].preview.chars().count(), PREVIEW_CHARS);
        reset();
        for short in [String::new(), "one\ntwo".to_string(), "ä".repeat(PREVIEW_CHARS)] {
            assert_eq!(clip_preview(&short), short);
        }
        let cut = clip_preview(&"ä".repeat(PREVIEW_CHARS + 1));
        assert_eq!(cut, format!("{}\n[… +41]", "ä".repeat(PREVIEW_CHARS - 40)));
        assert!(cut.chars().count() <= PREVIEW_CHARS);
        post(Request { preview: cut.clone(), ..Default::default() });
        assert_eq!(pending()[0].preview, cut, "post keeps the mark");
        reset();
    }

    #[cfg(unix)]
    #[test]
    fn a_child_process_reads_the_release_and_the_answer_over_the_socket_and_cannot_set_either() {
        let s = crate::cursor::test_state("socket");
        reset();
        let path = s.dir.join("sock-dir").join("d.sock");
        let sock = serve_at(&path).unwrap();
        assert_eq!(remote_at(&sock, "grant").unwrap().trim(), "0");
        // the socket has no command that sets a grant or an answer
        for cmd in ["grant\t10", "set\tgrant\t10", "answer\tagent-x\t111\tyes", "yes", "approve\tagent-x\t111"] {
            let said = remote_at(&sock, cmd).unwrap();
            assert!(said.trim() == "unknown" || said.trim() == "0", "{} -> {}", cmd, said);
        }
        assert_eq!(grant_left(), None);
        assert_eq!(remote_at(&sock, "grant").unwrap().trim(), "0");
        grant(5, "Penelope");
        let secs: u64 = remote_at(&sock, "grant").unwrap().trim().parse().unwrap();
        assert!(secs > 290 && secs <= 300);
        // the child posts a click, the person answers in the parent process, the child takes the answer
        assert_eq!(remote_at(&sock, "post\tagent-x\t111\tx\tsending messages\t\tSend").unwrap().trim(), "ok");
        assert_eq!(pending().len(), 1);
        assert_eq!(remote_at(&sock, "take\tagent-x\t111").unwrap().trim(), "none");
        assert!(answer("agent-x", "111", true));
        assert_eq!(remote_at(&sock, "take\tagent-x\t111").unwrap().trim(), "yes");
        assert_eq!(remote_at(&sock, "take\tagent-x\t111").unwrap().trim(), "none");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        reset();
    }
}
