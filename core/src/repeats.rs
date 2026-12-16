//! Repeated requests: the count that tells Penelope a person asks for the same thing again.
//!
//! Every request of a main turn is reduced to its set of words (lower case, no numbers, no punctuation). Two requests
//! are the same when their word sets overlap by 80 percent. The count of each request lives in
//! `.penelope/requests.json` as words only, never as the text of the message. A count needs two minutes since the one
//! before. On the third occurrence the end of the turn weighs a factory, a workflow or a skill (`learnoffer.rs`) and
//! asks the person once; this file only counts.
//!
//! `"suggest_factories": false` in `config.json` switches the factory offer off. Requests that are shorter than 4
//! words, longer than 80 words or start with `/` are not counted: they are answers, commands or pasted text, not tasks.

use crate::config::Ctx;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;

/// The occurrence that triggers the line.
pub const THRESHOLD: u64 = 3;
/// A request counts again only this many seconds after its last count, so a retry is not a repeat. This is on
/// purpose: a live test asked the same thing three times within 2 minutes and got no line, because those asks are one
/// request tried again (a failed run, a rephrase, a double send), not a task the person repeats over days. Lowering
/// the gap would offer a factory for a retry.
const MIN_GAP_SECS: u64 = 120;
const MIN_WORDS: usize = 4;
const MAX_WORDS: usize = 80;
const SAME: f64 = 0.8;
const MAX_ITEMS: usize = 200;
const KEEP_SECS: u64 = 60 * 24 * 3600;

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn path(ctx: &Ctx) -> std::path::PathBuf {
    ctx.root.join("requests.json")
}

/// The words of a request: letters only, lower case, at least two characters. Numbers and ids are dropped, so
/// "check PR 12" and "check PR 13" are one request.
pub fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphabetic()).filter(|w| w.chars().count() >= 2).map(|w| w.to_lowercase()).collect()
}

fn overlap(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(b).count() as f64 / a.union(b).count() as f64
}

/// True when the text is a request worth counting.
fn countable(text: &str) -> Option<BTreeSet<String>> {
    let t = text.trim();
    if t.starts_with('/') || t.starts_with("The weaker model could not finish") {
        return None;
    }
    let w = words(t);
    (w.len() >= MIN_WORDS && t.split_whitespace().count() <= MAX_WORDS).then_some(w)
}

fn load(ctx: &Ctx) -> Vec<Value> {
    fs::read_to_string(path(ctx)).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["items"].as_array().cloned()).unwrap_or_default()
}

fn save(ctx: &Ctx, items: &[Value]) {
    let _ = fs::create_dir_all(&ctx.root);
    let _ = fs::write(path(ctx), serde_json::to_string_pretty(&json!({"items": items})).unwrap_or_default());
}

fn item_words(item: &Value) -> BTreeSet<String> {
    item["words"].as_array().map(|a| a.iter().filter_map(|w| w.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// A short folder-safe name for the factory an offer proposes.
pub(crate) fn proposed_name(request: &str) -> String {
    let stop = ["the", "and", "for", "with", "that", "this", "please", "can", "you", "of", "to", "in", "on", "my", "me", "a", "an", "is", "it", "all", "der", "die", "das", "und", "ein", "eine", "bitte", "mir", "mein", "meine"];
    // The first two plain words in the order the person wrote them: "Run cargo clippy ..." becomes run-cargo.
    let lower = request.to_lowercase();
    let mut parts: Vec<&str> = lower.split(|c: char| !c.is_ascii_alphabetic()).filter(|x| x.len() >= 3 && !stop.contains(x)).take(2).collect();
    if parts.is_empty() { parts.push("task"); }
    let name = parts.join("-");
    if name.len() < 2 || !name.chars().next().map(|c| c.is_ascii_lowercase()).unwrap_or(false) { "task-factory".to_string() } else { name }
}

/// Counts one request and returns its count, 0 for a request that is not countable. A count within `MIN_GAP_SECS`
/// of the one before is a retry and returns the count as it was. Never offers or creates anything.
pub fn note(ctx: &Ctx, request: &str) -> u64 {
    let Some(w) = countable(request) else { return 0 };
    let clock = now();
    let mut items = load(ctx);
    items.retain(|i| clock.saturating_sub(i["last"].as_u64().unwrap_or(0)) < KEEP_SECS);
    let best = items.iter().enumerate().map(|(n, i)| (n, overlap(&w, &item_words(i)))).filter(|(_, o)| *o >= SAME)
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal)).map(|(n, _)| n);
    let count = match best {
        Some(n) => {
            let last = items[n]["last"].as_u64().unwrap_or(0);
            if clock.saturating_sub(last) >= MIN_GAP_SECS {
                items[n]["count"] = json!(items[n]["count"].as_u64().unwrap_or(0) + 1);
                items[n]["last"] = json!(clock);
            }
            items[n]["count"].as_u64().unwrap_or(0)
        }
        None => {
            items.push(json!({"words": w, "count": 1, "first": clock, "last": clock}));
            if items.len() > MAX_ITEMS {
                items.sort_by_key(|i| std::cmp::Reverse(i["last"].as_u64().unwrap_or(0)));
                items.truncate(MAX_ITEMS);
            }
            1
        }
    };
    save(ctx, &items);
    count
}

/// How often a request like this one was counted, 0 when it was never seen. The same-request rule is the one of `note`.
pub fn count_of(ctx: &Ctx, request: &str) -> u64 {
    let Some(w) = countable(request) else { return 0 };
    load(ctx).iter().filter(|i| overlap(&w, &item_words(i)) >= SAME).map(|i| i["count"].as_u64().unwrap_or(0)).max().unwrap_or(0)
}

/// True when a factory with a similar goal already exists: an offer would only repeat what the person has.
pub(crate) fn covered_request(ctx: &Ctx, request: &str) -> bool {
    let w = words(request);
    !w.is_empty() && crate::factories::goals(ctx).iter().any(|g| overlap(&w, &words(g)) >= 0.5)
}

/// The requests that were counted at least `THRESHOLD` times, as lines for `penelope factory suggest`.
pub fn candidates(ctx: &Ctx) -> Vec<(u64, String)> {
    let mut out: Vec<(u64, String)> = load(ctx).iter().filter(|i| i["count"].as_u64().unwrap_or(0) >= THRESHOLD)
        .map(|i| (i["count"].as_u64().unwrap_or(0), item_words(i).into_iter().collect::<Vec<_>>().join(" "))).collect();
    out.sort_by_key(|(c, _)| std::cmp::Reverse(*c));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tag: &str) -> (Ctx, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-repeats-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".penelope")).unwrap();
        (crate::config::load(&dir.join(".penelope")), dir)
    }

    /// Moves the last count of every stored request back, so the next one is no retry.
    fn age(ctx: &Ctx) {
        let mut items = load(ctx);
        for i in items.iter_mut() { i["last"] = json!(i["last"].as_u64().unwrap() - 3600); }
        save(ctx, &items);
    }

    #[test]
    fn numbers_and_wording_order_do_not_make_a_new_request() {
        assert_eq!(words("Check my PHP code, after change 12!"), words("check my php code after change 99"));
        assert!(overlap(&words("check my php code after every change"), &words("after every change check my php code")) >= SAME);
        assert!(overlap(&words("check my php code after every change"), &words("write the release notes for version two")) < 0.2);
    }

    #[test]
    fn the_third_identical_request_is_counted_and_nothing_is_created() {
        let (ctx, dir) = ctx("third");
        let ask = "Run cargo clippy and the tests of this repo and report the result";
        assert_eq!(note(&ctx, ask), 1);
        age(&ctx);
        assert_eq!(note(&ctx, "run cargo clippy and the tests of this repo, and report the result!"), 2);
        age(&ctx);
        assert_eq!(note(&ctx, "Run cargo clippy and the tests of this repo and report the result"), 3);
        assert_eq!(count_of(&ctx, ask), 3);
        assert_eq!(proposed_name(ask), "run-cargo");
        assert!(crate::factories::goals(&ctx).is_empty(), "counting creates nothing");
        assert!(crate::inbox::list(&ctx, false, None, 100).is_empty(), "the offer is the end of the turn's job, not the count's");
        assert_eq!(candidates(&ctx).len(), 1);
        // The file holds words, not the message.
        let stored = fs::read_to_string(path(&ctx)).unwrap();
        assert!(stored.contains("\"clippy\"") && !stored.contains("Run cargo clippy"), "{}", stored);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_retry_a_short_message_and_a_command_do_not_count() {
        let (ctx, dir) = ctx("skips");
        let ask = "Run cargo clippy and the tests of this repo and report the result";
        for _ in 0..5 { assert_eq!(note(&ctx, ask), 1); }        // five sends in the same minute are one request
        assert_eq!(load(&ctx)[0]["count"], 1);
        for short in ["yes", "go on please", "/factory list now please"] {
            for _ in 0..4 { age(&ctx); assert_eq!(note(&ctx, short), 0); }
        }
        assert_eq!(load(&ctx).len(), 1, "short messages and commands are not stored");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_request_that_a_factory_already_covers_is_known() {
        let (ctx, dir) = ctx("covered");
        fs::create_dir_all(ctx.root.join("clusters/profiles")).unwrap();
        fs::write(ctx.root.join("clusters/profiles/base.json"), r#"{"name":"base","workers":[{"name":"one","role":"worker","model":"main","task":"Do one thing."}],
            "validator":{"name":"check","role":"judge","model":"judge","task":"Check it."},"max_models":2,"max_steps":3,"retries":0,"worktree":false}"#).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        crate::factories::new_factory(&ctx, "clippy", "base", Some("3h"), None, None, "Run cargo clippy and the tests of this repo and report the result", false, false).unwrap();
        let ask = "Run cargo clippy and the tests of this repo and report the result";
        assert!(covered_request(&ctx, ask) && !covered_request(&ctx, "write the release notes for version two"));
        let _ = fs::remove_dir_all(&dir);
    }
}
