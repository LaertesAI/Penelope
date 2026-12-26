//! Skill lookup at the start of a session.
//!
//! The first request of a session is matched against the skills of the project: their names, project, topic and
//! descriptions, and the knowledge graph (`memory_find`), where every new skill leaves a note under `skills/NAME`. The
//! best score decides:
//!
//! - at or above `skills.load_without_asking` (default 0.6): the skill is loaded and one line says so;
//! - from `skills.ask_from` (default 0.2) up to that: one question through the question dialog, only when somebody can
//!   answer (`crate::ask::available()`). "Yes, use it" is the recommended answer when the score is in the upper half of
//!   the band;
//! - below `skills.ask_from`: nothing happens.
//!
//! The own score of a skill is the sum over the content words of the request: 3 for a word in the name or the project,
//! 2 for the topic, 1 for the description, 2 for a name word that shares the first 5 letters; divided by 3 times the
//! number of words. A request that names every word of a skill name scores 1.0; one word of five scores 0.2. The
//! graph score is the `memory_find` score of a note that names the skill. The best of the two counts.
//!
//! The value 0.6 is a guess. It needs a measured series (see docs/SKILLS.md). A skill that is `unproven` is never
//! loaded without asking.
//!
//! The lookup also runs the daily care run (`skillcare::care_if_due`), because both belong to the start of a session.

use crate::ask::{Answer, Opt, Question, Reply};
use crate::config::Ctx;
use crate::i18n::{pick, Lang};
use std::collections::BTreeSet;

pub const DEFAULT_LOAD: f64 = 0.6;
pub const DEFAULT_ASK: f64 = 0.2;

/// `(load_without_asking, ask_from)` from the configuration, with the low value never above the high one.
pub fn thresholds(ctx: &Ctx) -> (f64, f64) {
    let high = ctx.cfg["skills"]["load_without_asking"].as_f64().unwrap_or(DEFAULT_LOAD).clamp(0.05, 1.0);
    let low = ctx.cfg["skills"]["ask_from"].as_f64().unwrap_or(DEFAULT_ASK).clamp(0.01, high);
    (high, low)
}

const STOP: &[&str] = &["of", "to", "in", "on", "at", "is", "it", "an", "as", "be", "by", "or", "we", "my", "me", "do", "so", "if", "am", "us", "up", "the", "and", "for", "with", "that", "this", "from", "into", "please", "can", "you", "how", "what", "why", "our", "your", "are", "was",
    "bitte", "und", "der", "die", "das", "ein", "eine", "einen", "mit", "für", "fuer", "ich", "wir", "mir", "mal", "noch", "auch", "ist", "sind", "nicht", "wie", "was"];

/// The content words of a text: lower case letters and digits, two characters or more, no filler word.
pub fn tokens(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() >= 2 && !STOP.contains(w)) {
        if !out.iter().any(|o| o == w) {
            out.push(w.to_string());
        }
    }
    out
}

fn stem5(w: &str) -> String {
    w.chars().take(5).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub name: String,
    pub score: f64,
    /// False for an `unproven` skill or one with a `taint:` key: it may be offered, never loaded without asking.
    pub proven: bool,
}

/// The score of every skill for a request, best first, only those at `floor` or above. `graph` holds the text and the
/// score of each pointer that `memory_find` returned for the request.
pub fn score_skills(ctx: &Ctx, request: &str, graph: &[(String, f64)], floor: f64) -> Vec<Hit> {
    let words = tokens(request);
    if words.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for (name, description) in crate::skills::list(ctx) {
        let text = crate::skills::body(ctx, &name).unwrap_or_default();
        let name_words = tokens(&name.replace(['-', '_'], " "));
        let project = tokens(&crate::skills::front(&text, "project").unwrap_or_default());
        let topic = tokens(&crate::skills::front(&text, "topic").unwrap_or_default());
        let desc = tokens(&description);
        let mut sum = 0.0;
        for w in &words {
            let long = w.chars().count() >= 5;
            let value = if name_words.contains(w) || project.contains(w) { 3.0 }
                else if topic.contains(w) { 2.0 }
                else if long && name_words.iter().any(|n| n.chars().count() >= 5 && stem5(n) == stem5(w)) { 2.0 }
                else if desc.contains(w) { 1.0 }
                else { 0.0 };
            sum += value;
        }
        let own = sum / (3.0 * words.len() as f64);
        let from_graph = graph.iter().filter(|(hay, _)| hay.to_lowercase().contains(&name)).map(|(_, s)| *s).fold(0.0, f64::max);
        let score = own.max(from_graph);
        if score >= floor {
            hits.push(Hit { score: (score * 100.0).round() / 100.0, proven: crate::skillcare::usage(ctx, &name).proof != "unproven" && crate::skills::front(&text, "taint").map(|t| t.is_empty()).unwrap_or(true), name });
        }
    }
    hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.name.cmp(&b.name)));
    hits
}

/// The pointers of `memory_find` for the request, as haystack text and score. Notes are level 3, so the search includes
/// them; `score_skills` keeps only a pointer that names an existing skill and nothing else leaves this module.
fn graph_pointers(ctx: &Ctx, request: &str) -> Vec<(String, f64)> {
    crate::graph::cached(ctx).find(request, 8, true).into_iter().map(|p| (format!("{} {} {}", p.id, p.title, p.line), p.score)).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Nothing,
    Load(Hit),
    Ask(Hit),
}

/// What to do with the best hit. An unproven skill, and a skill whose front matter names a tainted source (`taint:`), is
/// never loaded without asking.
pub fn decide(ctx: &Ctx, hits: &[Hit]) -> Decision {
    let (high, low) = thresholds(ctx);
    match hits.first() {
        Some(h) if h.score >= high && h.proven => Decision::Load(h.clone()),
        Some(h) if h.score >= low => Decision::Ask(h.clone()),
        _ => Decision::Nothing,
    }
}

/// The question of the ask band. The recommended answer comes first: "Yes, use it" in the upper half of the band.
pub fn question(ctx: &Ctx, hit: &Hit) -> Question {
    let (high, low) = thresholds(ctx);
    let closer_to_high = hit.score >= (high + low) / 2.0;
    let desc = crate::skills::list(ctx).into_iter().find(|(n, _)| *n == hit.name).map(|(_, d)| d).unwrap_or_default();
    let lang = crate::i18n::of(&ctx.cfg);
    let yes = Opt { label: yes_label(lang).into(), description: if closer_to_high {
        pick(lang, "recommended: the match is close to the safe threshold", "empfohlen: der Treffer liegt nah an der sicheren Schwelle", "recomendado: la coincidencia está cerca del umbral seguro")
    } else {
        pick(lang, "loads the skill into this session", "lädt den Skill in diese Sitzung", "carga el skill en esta sesión")
    }.into() };
    let no = Opt { label: pick(lang, "No, without it", "Nein, ohne", "No, sin él").into(), description: if closer_to_high {
        pick(lang, "works without the skill", "arbeitet ohne den Skill", "trabaja sin el skill")
    } else {
        pick(lang, "recommended: the match is uncertain", "empfohlen: der Treffer ist unsicher", "recomendado: la coincidencia es incierta")
    }.into() };
    Question {
        question: format!("The skill \"{}\" may fit this request (score {:.2}): {}. Use it?", hit.name, hit.score, desc.chars().take(120).collect::<String>()),
        header: "Skill".into(),
        options: if closer_to_high { vec![yes, no] } else { vec![no, yes] },
        multi_select: false,
        allow_text: false,
                diff: String::new(), cwd: String::new(), login: None }
}

fn yes_label(lang: Lang) -> &'static str {
    pick(lang, "Yes, use it", "Ja, nutzen", "Sí, usarlo")
}

/// True when the reply chose the yes of `question`, in any language.
fn said_yes(reply: &Reply) -> bool {
    matches!(reply, Reply::Answers(a) if a.first().map(|x: &Answer| x.labels.iter().any(|l| [Lang::En, Lang::De, Lang::Es].iter().any(|lang| l == yes_label(*lang)))).unwrap_or(false))
}

/// What the start of a session found: lines for the person and a body for the prompt.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Start {
    pub lines: Vec<String>,
    pub body: Option<String>,
}

/// A skill as the model reads it: the description line and the body. The rest of the front matter (name, source,
/// project, topic, signal, signal detail, sessions, created) serves `penelope skills why` and the care run; the model
/// gains nothing from it, so it stays out of the prompt.
pub(crate) fn for_prompt(text: &str) -> String {
    let Some(rest) = text.strip_prefix("---\n") else { return text.to_string() };
    let Some((front, body)) = rest.split_once("\n---") else { return text.to_string() };
    let description = front.lines().find_map(|l| l.strip_prefix("description:")).map(str::trim).unwrap_or("");
    let body = body.trim_start_matches('-').trim();
    if description.is_empty() { body.to_string() } else { format!("{}\n\n{}", description, body) }
}

/// The lookup with the graph pointers and the asking function given, so a test needs no dialog.
pub fn start_with(ctx: &Ctx, request: &str, graph: &[(String, f64)], can_ask: bool, ask: &dyn Fn(&[Question]) -> Reply) -> Start {
    let mut start = Start::default();
    let (_, low) = thresholds(ctx);
    let hits = score_skills(ctx, request, graph, low);
    let chosen = match decide(ctx, &hits) {
        Decision::Nothing => None,
        Decision::Load(h) => Some((h, false)),
        Decision::Ask(h) if can_ask => Some((h, true)),
        Decision::Ask(_) => None,
    };
    let Some((hit, asked)) = chosen else { return start };
    if asked && !said_yes(&ask(&[question(ctx, &hit)])) {
        return start;
    }
    let Some(body) = crate::skills::body(ctx, &hit.name) else { return start };
    crate::skillcare::touch(ctx, &hit.name);
    let why = crate::skillcare::why_text(ctx, &hit.name).ok().and_then(|t| t.lines().nth(1).map(|l| l.trim().to_string())).unwrap_or_default();
    start.lines.push(format!("skill {} {} (score {:.2}). {}", hit.name, if asked { "loaded after your yes" } else { "loaded without asking" }, hit.score, why));
    start.body = Some(for_prompt(&body).chars().take(12_000).collect());
    start
}

/// The first request of a session: the daily care run, then the lookup. Nothing happens when the project has no skill.
pub fn at_start(ctx: &Ctx, request: &str) -> Start {
    crate::skillworth::seed_seen(ctx);
    let care = crate::skillcare::care_if_due(ctx);
    let mut start = if crate::skills::list(ctx).is_empty() {
        Start::default()
    } else {
        let graph = graph_pointers(ctx, request);
        let timeout = crate::ask::timeout_secs(ctx);
        start_with(ctx, request, &graph, crate::ask::available(), &|qs| crate::ask::ask_questions(qs, timeout))
    };
    for line in care.into_iter().rev() {
        start.lines.insert(0, format!("skill care: {}", line));
    }
    start
}

/// Words shared by two texts, as a share of all words of both. Used to compare turns.
pub(crate) fn overlap(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(b).count() as f64 / a.union(b).count() as f64
}

/// Tokenizes text into normalized words (length >= 3) for topic-shift comparison.
pub(crate) fn turn_words(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(String::from)
        .collect()
}

/// Mid-session auto-match: finds a proven learned skill not yet loaded in this session that scores at or above the
/// auto-load threshold. Returns `(name, body)`.
pub fn for_turn(ctx: &Ctx, request: &str, already: &BTreeSet<String>) -> Option<(String, String)> {
    if crate::skills::list(ctx).is_empty() {
        return None;
    }
    let (high, low) = thresholds(ctx);
    let graph = graph_pointers(ctx, request);
    let hits = score_skills(ctx, request, &graph, low);
    let hit = hits.into_iter().find(|h| h.score >= high && h.proven && !already.contains(&h.name))?;
    let body = crate::skills::body(ctx, &hit.name)?;
    crate::skillcare::touch(ctx, &hit.name);
    Some((hit.name, for_prompt(&body).chars().take(12_000).collect()))
}

/// Zero-cost error-triggered skill lookup: when a tool fails, returns a 1-line hint if a proven learned skill matches.
pub fn hint_for_error(ctx: &Ctx, error_text: &str) -> Option<String> {
    if crate::skills::list(ctx).is_empty() {
        return None;
    }
    let first = error_text.lines().next().unwrap_or(error_text);
    let hits = score_skills(ctx, first, &[], 0.5);
    let hit = hits.into_iter().find(|h| h.proven)?;
    Some(format!("[skill hint: \"{}\" matches this error — call skill(name=\"{}\")]", hit.name, hit.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    fn ctx(tag: &str) -> (Ctx, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-skilluse-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        crate::skills::write_meta(&ctx, "ui-creation-laertes", "The accepted UI design of the laertes project, with its colors and layout.", "Use the dark theme with orange accents and a calm layout.",
            &[("project", "laertes".into()), ("topic", "ui creation".into()), ("signal", "accepted".into())]).unwrap();
        (ctx, dir)
    }

    fn never(_: &[Question]) -> Reply {
        panic!("the dialog must not open")
    }

    #[test]
    fn the_thresholds_are_config_values_with_the_stated_defaults() {
        let (mut ctx, dir) = ctx("conf");
        assert_eq!(thresholds(&ctx), (0.6, 0.2));
        ctx.cfg["skills"] = json!({"load_without_asking": 0.8, "ask_from": 0.3});
        assert_eq!(thresholds(&ctx), (0.8, 0.3));
        ctx.cfg["skills"] = json!({"load_without_asking": 0.4, "ask_from": 0.9});
        assert_eq!(thresholds(&ctx), (0.4, 0.4), "the low value never passes the high one");
        assert_eq!(crate::config::default_config()["skills"]["load_without_asking"], 0.6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_high_score_loads_without_asking_and_counts_a_use() {
        let (ctx, dir) = ctx("high");
        let s = start_with(&ctx, "Revise the UI creation for laertes", &[], true, &never);
        assert_eq!(s.lines.len(), 1, "{:?}", s);
        assert!(s.lines[0].contains("ui-creation-laertes loaded without asking") && s.lines[0].contains("score 0.75"), "{}", s.lines[0]);
        assert!(s.body.unwrap().contains("dark theme"));
        assert_eq!(crate::skillcare::usage(&ctx, "ui-creation-laertes").use_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_middle_score_asks_once_and_loads_only_after_a_yes() {
        let (ctx, dir) = ctx("mid");
        let asked: RefCell<Vec<Question>> = RefCell::new(Vec::new());
        let yes = |qs: &[Question]| { asked.borrow_mut().extend(qs.to_vec()); Reply::Answers(vec![Answer { labels: vec!["Yes, use it".into()], text: None, closed: false }]) };
        let no = |_: &[Question]| Reply::Answers(vec![Answer { labels: vec!["No, without it".into()], text: None, closed: false }]);
        // 2 of 5 words in the name: 0.4, the upper half of 0.2 to 0.6
        let request = "improve the settings page of the laertes ui";
        let s = start_with(&ctx, request, &[], true, &yes);
        assert!(s.lines[0].contains("loaded after your yes") && s.body.is_some(), "{:?}", s);
        let q = &asked.borrow()[0];
        assert_eq!(q.options[0].label, "Yes, use it", "a score of 0.4 is closer to 0.6 than to 0.2: yes is recommended and first");
        assert!(q.options[0].description.contains("recommended") && !q.allow_text);
        assert_eq!(crate::skillcare::usage(&ctx, "ui-creation-laertes").use_count, 1);
        let s = start_with(&ctx, request, &[], true, &no);
        assert_eq!(s, Start::default(), "a no loads nothing");
        assert_eq!(crate::skillcare::usage(&ctx, "ui-creation-laertes").use_count, 1);
        // closed, timed out or nobody there: nothing loads
        assert_eq!(start_with(&ctx, request, &[], true, &|_| Reply::Closed), Start::default());
        assert_eq!(start_with(&ctx, request, &[], true, &|_| Reply::TimedOut(5)), Start::default());
        // without a dialog the band does nothing and never calls ask
        assert_eq!(start_with(&ctx, request, &[], false, &never), Start::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lower_middle_score_recommends_no_and_a_low_score_does_nothing() {
        let (ctx, dir) = ctx("low");
        let hit = Hit { name: "ui-creation-laertes".into(), score: 0.25, proven: true };
        let q = question(&ctx, &hit);
        assert_eq!(q.options[0].label, "No, without it");
        assert_eq!(q.options[1].label, "Yes, use it");
        let mut german = ctx.clone();
        german.cfg["language"] = json!("de");
        assert_eq!(question(&german, &hit).options[1].label, "Ja, nutzen");
        assert!(said_yes(&Reply::Answers(vec![Answer { labels: vec!["Ja, nutzen".into()], text: None, closed: false }])));
        // one word in six: below 0.2
        assert_eq!(start_with(&ctx, "tidy the build scripts and the docs of laertes today please", &[], true, &never), Start::default());
        assert_eq!(start_with(&ctx, "write a poem about the sea", &[], true, &never), Start::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_graph_score_can_raise_a_skill_and_an_unproven_skill_is_always_asked() {
        let (ctx, dir) = ctx("graph");
        let graph = vec![("skills/ui-creation-laertes Skill ui-creation-laertes: the accepted design".to_string(), 0.7)];
        let hits = score_skills(&ctx, "make the thing pretty again", &graph, 0.2);
        assert_eq!(hits[0].score, 0.7);
        assert!(matches!(decide(&ctx, &hits), Decision::Load(_)));
        crate::skillcare::set_proof(&ctx, "ui-creation-laertes", "unproven", "test").unwrap();
        let hits = score_skills(&ctx, "make the thing pretty again", &graph, 0.2);
        assert!(!hits[0].proven && matches!(decide(&ctx, &hits), Decision::Ask(_)), "an unproven skill is never loaded without asking");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_skill_that_names_a_tainted_source_is_asked_never_loaded_alone() {
        let (ctx, dir) = ctx("taintskill");
        crate::skills::write_meta(&ctx, "web-notes-laertes", "Notes taken from a fetched page for laertes.", "A body that is long enough for the writer.",
            &[("project", "laertes".into()), ("taint", "fetch https://e.example".into())]).unwrap();
        let hits = score_skills(&ctx, "web notes laertes", &[], 0.2);
        assert!(hits[0].score >= 0.6 && !hits[0].proven);
        assert!(matches!(decide(&ctx, &hits), Decision::Ask(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_note_of_a_new_skill_is_found_by_memory_find() {
        let (ctx, dir) = ctx("note");
        crate::memory::Memory::open(&ctx.root).note("skills/ui-creation-laertes", "Skill ui-creation-laertes: the accepted UI design of laertes.");
        let found = graph_pointers(&ctx, "ui creation laertes design");
        assert!(found.iter().any(|(hay, score)| hay.contains("ui-creation-laertes") && *score >= 0.2), "{:?}", found);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn at_start_runs_the_care_run_and_reports_it() {
        let (ctx, dir) = ctx("care");
        let clock = crate::skillcare::now();
        crate::skills::write(&ctx, "ancient-skill", "An old skill nobody uses anymore.", "A body that is long enough for the writer.").unwrap();
        let path = ctx.root.join("skills/ancient-skill/.usage.json");
        std::fs::write(&path, json!({"use_count": 1, "last_used_at": clock - 60 * 86_400, "created_at": clock - 90 * 86_400, "state": "active"}).to_string()).unwrap();
        let s = at_start(&ctx, "write a poem about the sea");
        assert!(s.lines.iter().any(|l| l.starts_with("skill care: archived ancient-skill")), "{:?}", s);
        assert!(ctx.root.join("skills/.archive/ancient-skill/SKILL.md").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
