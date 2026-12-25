//! Which web pages the browser of ScreenCodec may open, and the question to the person for a new one.
//!
//! The list is `screencodec.hosts`: names, `*.example.org` for subdomains, `*` for the whole public web (ScreenCodec
//! itself refuses private and local addresses behind `*`). The local hosts are always there. Before 25.12.2026 a page
//! outside the list was refused with a hint to edit `config.json`, so on a new PC no page of the web could be opened at
//! all. Now the person is asked once. A model cannot answer: the question goes through `ask::confirm_here`, and where
//! nobody can answer, the page stays closed.

use crate::ask::{Answer, Opt, Question, Reply};
use crate::config::Ctx;
use serde_json::json;

pub const PAGE_SESSION: &str = "Yes, in this chat";
pub const PAGE_ALWAYS: &str = "Yes, always this website";
pub const WEB_ALWAYS: &str = "Yes, every public website";

const GRANT: &str = "screen.host:";

/// The host of an http or https address, in lower case without port and user part. None when there is none or when the
/// text has a character that does not belong in a host name.
pub fn host_of(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#', '\\']).next()?;
    let host_port = authority.rsplit('@').next()?;
    if let Some(v6) = host_port.strip_prefix('[') {
        return v6.split(']').next().map(|h| format!("[{}]", h.to_ascii_lowercase()));
    }
    let host = host_port.split(':').next()?.trim_end_matches('.').to_ascii_lowercase();
    let good = !host.is_empty() && host.len() <= 253 && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    good.then_some(host)
}

/// A line of the list as the person types it: a host, `*.host` or `*`. An address becomes its host.
pub fn clean_entry(text: &str) -> Option<String> {
    let t = text.trim();
    if t == "*" {
        return Some(t.to_string());
    }
    let (star, name) = match t.strip_prefix("*.") {
        Some(n) => ("*.", n),
        None => ("", t),
    };
    let url = if name.contains("://") { name.to_string() } else { format!("https://{}", name) };
    host_of(&url).filter(|h| star.is_empty() || h.contains('.')).map(|h| format!("{}{}", star, h))
}

fn listed(list: &str, host: &str) -> bool {
    list.split(',').map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty())
        .any(|h| h == "*" || h == host || h.strip_prefix('*').map(|tail| tail.starts_with('.') && host.ends_with(tail)).unwrap_or(false))
}

fn switched_off(ctx: &Ctx) -> bool {
    crate::config::screen_hosts(ctx).is_empty()
}

/// The list ScreenCodec starts with: the settings and the yes of this chat.
pub fn for_run(ctx: &Ctx) -> String {
    let mut list = crate::config::screen_hosts(ctx);
    if list.is_empty() {
        return list;
    }
    for h in crate::permissions::session_keys(ctx, GRANT) {
        if !listed(&list, &h) {
            list.push(',');
            list.push_str(&h);
        }
    }
    list
}

fn question(host: &str, who: &str) -> Question {
    let mut q = Question::plain(
        format!("{} wants to open {} in the browser. Allow it?", who, host),
        "Website".to_string(),
        vec![
            Opt { label: crate::permissions::NO.to_string(), description: "the page stays closed".to_string() },
            Opt { label: PAGE_SESSION.to_string(), description: host.to_string() },
            Opt { label: PAGE_ALWAYS.to_string(), description: "writes the website into the settings".to_string() },
            Opt { label: WEB_ALWAYS.to_string(), description: "no question for pages again; private and local addresses stay closed".to_string() },
        ],
        false,
        false,
    );
    q.allow_text = false;
    q
}

fn refused(host: &str, why: &str) -> String {
    format!("NOT opened. {} {}. Person: Settings, Screen, Websites in the desktop app, or penelope screen hosts add {}. \
Do not try another address of the same page. Instead: read the page with fetch, or tell the person.", host, why, host)
}

/// Adds one entry to `screencodec.hosts` in the settings file.
pub fn add(ctx: &Ctx, entry: &str) -> Result<String, String> {
    let entry = clean_entry(entry).ok_or("NOT saved. Give a host such as example.org, *.example.org or *.")?;
    change(ctx, |list| {
        if !list.contains(&entry) {
            list.push(entry.clone());
        }
    })
}

/// Takes one entry out of the settings file.
pub fn remove(ctx: &Ctx, entry: &str) -> Result<String, String> {
    let entry = clean_entry(entry).ok_or("NOT saved. Give a host of the list.")?;
    change(ctx, |list| list.retain(|h| h != &entry))
}

fn change(ctx: &Ctx, f: impl FnOnce(&mut Vec<String>)) -> Result<String, String> {
    let now = crate::config::load(&ctx.root);
    let mut list = entries(&now);
    f(&mut list);
    let mut copy = Ctx { root: ctx.root.clone(), cfg: now.cfg.clone() };
    copy.cfg["screencodec"]["hosts"] = json!(list.join(","));
    crate::config::save_paths(&copy, &[&["screencodec", "hosts"]])?;
    Ok(list.join(","))
}

/// The entries of the person, without the local hosts Penelope adds.
pub fn entries(ctx: &Ctx) -> Vec<String> {
    let raw = ctx.cfg["screencodec"]["hosts"].as_str().unwrap_or("");
    let mut out: Vec<String> = Vec::new();
    for h in raw.split(',').filter_map(clean_entry) {
        if !out.contains(&h) && !raw.eq_ignore_ascii_case("none") && !raw.eq_ignore_ascii_case("off") {
            out.push(h);
        }
    }
    out
}

/// Checks a page before ScreenCodec opens it, and asks the person for a new website.
pub fn gate(ctx: &Ctx, url: &str, who: &str) -> Result<(), String> {
    match crate::ask::confirm_here(ctx) {
        Some(ask) => gate_with(ctx, url, who, Some(ask.as_ref())),
        None => gate_with(ctx, url, who, None),
    }
}

type Ask<'a> = &'a dyn Fn(&[Question]) -> Reply;

fn gate_with(ctx: &Ctx, url: &str, who: &str, ask: Option<Ask>) -> Result<(), String> {
    if url == "about:blank" {
        return Ok(());
    }
    let Some(host) = host_of(url) else { return Err("NOT opened. The address has no valid host.".to_string()) };
    if switched_off(ctx) {
        return Err(refused(&host, "stays closed: websites are switched off (screencodec.hosts is none)"));
    }
    // The settings may have changed since this chat started: another window, or a yes a moment ago.
    if listed(&for_run(ctx), &host) || listed(&crate::config::screen_hosts(&crate::config::load(&ctx.root)), &host) {
        return Ok(());
    }
    let Some(ask) = ask else { return Err(refused(&host, "is not on the list of allowed websites, and nobody can answer here")) };
    let said = match ask(&[question(&host, who)]) {
        Reply::Answers(a) => a.first().map(Answer::line).unwrap_or_default(),
        _ => return Err(refused(&host, "is not on the list of allowed websites, and the question got no answer")),
    };
    match said.as_str() {
        PAGE_SESSION => crate::permissions::grant_session_in(ctx, &format!("{}{}", GRANT, host)),
        PAGE_ALWAYS => { add(ctx, &host)?; crate::permissions::grant_session_in(ctx, &format!("{}{}", GRANT, host)); }
        WEB_ALWAYS => { add(ctx, "*")?; crate::permissions::grant_session_in(ctx, &format!("{}*", GRANT)); }
        _ => return Err(format!("NOT opened. The person said no to {}. Do not ask again in this turn.", host)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str) -> (std::path::PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("penelope-webhosts-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut c = crate::config::load(&dir.join(".penelope"));
        c.cfg["_session"] = json!(format!("web-{}", tag));
        (dir, c)
    }

    fn says(label: &'static str) -> impl Fn(&[Question]) -> Reply {
        move |q: &[Question]| {
            assert!(q[0].options.iter().any(|o| o.label == label), "{} is offered", label);
            Reply::Answers(vec![Answer::chosen(label)])
        }
    }

    #[test]
    fn the_host_of_an_address_is_the_one_a_browser_would_open() {
        for (url, want) in [
            ("https://de.wikipedia.org/wiki/Webstuhl", Some("de.wikipedia.org")),
            ("https://Example.ORG.:8443/a", Some("example.org")),
            ("https://good.org@evil.org/", Some("evil.org")),
            ("https://evil.org\\@good.org/", Some("evil.org")),
            ("http://[::1]:80/", Some("[::1]")),
            ("ftp://example.org", None),
            ("https:///x", None),
            ("https://a b.org/", None),
            ("https://a,b.org/", None),
        ] {
            assert_eq!(host_of(url).as_deref(), want, "{}", url);
        }
        assert_eq!(clean_entry(" https://example.org/a?b ").as_deref(), Some("example.org"));
        assert_eq!(clean_entry("*.Example.org").as_deref(), Some("*.example.org"));
        assert_eq!(clean_entry("*.org,evil"), None);
        assert_eq!(clean_entry("*.com"), None, "a whole top level domain is no entry");
    }

    #[test]
    fn a_new_website_needs_the_yes_of_the_person() {
        let (dir, c) = ctx("ask");
        let url = "https://de.wikipedia.org/";
        let e = gate_with(&c, url, "scout", None).unwrap_err();
        assert!(e.contains("NOT opened") && e.contains("nobody can answer") && e.contains("screen hosts add de.wikipedia.org"), "{}", e);
        assert!(gate_with(&c, url, "scout", Some(&|_| Reply::Nobody)).is_err());
        assert!(gate_with(&c, url, "scout", Some(&says(crate::permissions::NO))).unwrap_err().contains("said no"));
        assert!(!listed(&for_run(&c), "de.wikipedia.org"), "a no changes nothing");
        gate_with(&c, "http://localhost:8080/", "scout", None).unwrap();
        // one yes for the chat: the list of the run holds it, the settings do not
        gate_with(&c, url, "scout", Some(&says(PAGE_SESSION))).unwrap();
        gate_with(&c, url, "scout", None).unwrap();
        assert!(for_run(&c).ends_with(",de.wikipedia.org"), "{}", for_run(&c));
        assert!(entries(&crate::config::load(&c.root)).is_empty());
        assert!(gate_with(&c, "https://wikipedia.org.evil.net/", "scout", None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn always_writes_the_settings_and_the_whole_web_is_a_star() {
        let (dir, c) = ctx("always");
        gate_with(&c, "https://example.org/a", "scout", Some(&says(PAGE_ALWAYS))).unwrap();
        assert_eq!(entries(&crate::config::load(&c.root)), vec!["example.org"]);
        gate_with(&c, "https://other.net/", "scout", Some(&says(WEB_ALWAYS))).unwrap();
        assert_eq!(entries(&crate::config::load(&c.root)), vec!["example.org", "*"]);
        gate_with(&c, "https://third.example.com/", "scout", None).unwrap();
        assert_eq!(remove(&c, "*").unwrap(), "example.org");
        assert_eq!(add(&c, "EXAMPLE.org").unwrap(), "example.org", "no entry twice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn none_keeps_every_website_closed_and_asks_nobody() {
        let (dir, mut c) = ctx("none");
        c.cfg["screencodec"]["hosts"] = json!("none");
        let e = gate_with(&c, "https://example.org/", "scout", Some(&|_| panic!("no question"))).unwrap_err();
        assert!(e.contains("switched off"), "{}", e);
        assert_eq!(for_run(&c), "");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
