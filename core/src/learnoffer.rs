//! Build offers: after a run Penelope weighs whether a skill, a workflow or a factory pays off, asks the person, and
//! builds only after a yes.
//!
//! `skillworth::observe` gathers the signals of a run and `decide` picks the kind. `decide` is a pure function:
//!
//! - Skill: knowledge and steps for one topic. Picked after a struggle, for a language the project had not used, after
//!   an iteration the person accepted, and for a request asked the third time whose working calls edit files.
//! - Workflow: a fixed row of steps that the agent starts itself with `workflow_run`. Picked for a request asked the
//!   third time whose working calls only run commands and read. No step depends on a file the agent wrote, so the same
//!   steps replay.
//! - Factory: a recurring order with a result, on a timer. Picked for a request asked the third time that asks for a
//!   result (a report, a check, a summary) or names a schedule.
//!
//! Struggle: one episode is a request and the corrections that follow it. It counts as a struggle with at least
//! `STRUGGLE_FAILS` failed tool calls and `STRUGGLE_CORRECTIONS` corrections of the person ("nein", "so nicht",
//! "versuch nochmal"), once a turn ends with working calls. The constants carry the reasons.
//!
//! Nothing is built without the person. The offer is stored in the work file of `skillworth.rs` (key `offers`), its
//! details go to the inbox (`build_suggestion`), and the chat gets one short question that never reaches the model. "build it" (or `penelope skills yes ID`) builds it through the paths of `skill_new`, `workflow_new` and
//! `factory_new`. "no thanks" (or `penelope skills no ID`) declines it, and a declined name is never offered again. A
//! run makes one offer at most, and none for a name that exists or a request that a factory covers.
//! `"suggest_builds": false` in `config.json` switches the offers off, `"suggest_factories": false` the factory kind.
//!
//! Lessons: a failed command that a later call of the same program fixed in the same run goes to the shared memory
//! (`memory_note_scope` with scope `global`) when it holds for every project. That needs a general program (ssh, git,
//! a mail client, tmux) and a lesson without a relative path or the project name.

use crate::config::Ctx;
use serde_json::{json, Value};

/// Failed calls of one episode before it counts as a struggle. `tools::in_trouble` also flags ordinary misses, such as
/// an edit whose old text moved or a path typed wrong, and one or two of those occur in normal turns. A third failure
/// in one episode means the agent did not know the way.
pub const STRUGGLE_FAILS: usize = 3;
/// Corrections of the person in one episode before it counts as a struggle. One correction is often a change of mind
/// or a detail the request left out. A second one means the person had to steer again. Both counts are needed:
/// failures without a correction mean the agent found the way alone (the lessons cover that), corrections without
/// failures mean an iteration on taste (the `accepted` signal covers that).
pub const STRUGGLE_CORRECTIONS: usize = 2;
/// Working calls the last turn of a struggle needs: the skill holds the way that worked, so there must be one.
pub const STRUGGLE_MIN_WORKED: usize = 2;
/// The occurrence of a request that counts as a repeat, as in `repeats.rs`.
const REPEAT: u64 = crate::repeats::THRESHOLD;
/// Working calls a turn needs to teach anything, as in `skillworth.rs`.
const MIN_CALLS: usize = 3;
/// Offers kept in the work file, the newest. Declined ones stay too, so their names are not offered again.
const KEEP: usize = 200;
/// Lessons one run writes at most.
const MAX_LESSONS: usize = 2;

/// Programs whose lessons hold in every project. Build tools such as cargo or npm are left out: their arguments name
/// the crates, scripts and folders of one project.
const GENERAL: &[&str] = &["ssh", "scp", "sftp", "rsync", "git", "gh", "glab", "docker", "podman", "systemctl", "journalctl", "curl", "wget",
    "tmux", "screen", "mail", "mailx", "himalaya", "msmtp", "mutt", "neomutt", "notmuch", "sendmail", "gpg", "kubectl", "ip", "nmcli",
    "ufw", "crontab", "pacman", "apt", "dnf", "brew", "xdotool", "wmctrl", "ydotool", "flatpak", "ffmpeg"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Skill,
    Workflow,
    Factory,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::Skill => "skill",
            Kind::Workflow => "workflow",
            Kind::Factory => "factory",
        }
    }

    /// The model tool whose path builds this kind.
    pub fn tool(self) -> &'static str {
        match self {
            Kind::Skill => "skill_new",
            Kind::Workflow => "workflow_new",
            Kind::Factory => "factory_new",
        }
    }

    fn parse(word: &str) -> Option<Kind> {
        match word {
            "skill" => Some(Kind::Skill),
            "workflow" => Some(Kind::Workflow),
            "factory" => Some(Kind::Factory),
            _ => None,
        }
    }
}

/// What one run showed. `skillworth::observe` fills it.
#[derive(Clone, Debug, Default)]
pub struct Signals {
    /// The episode crossed both struggle thresholds and ended with working calls.
    pub struggle: bool,
    /// A language or framework that the project had not used before.
    pub language: bool,
    /// The person accepted a long iteration.
    pub accepted: bool,
    /// How often the request was counted (`repeats::count_of`).
    pub repeats: u64,
    /// Working calls of this turn.
    pub worked_calls: usize,
    /// Working calls of this turn that wrote or edited a file.
    pub edits: usize,
    /// The request asks for a result: a report, a check, a summary.
    pub wants_result: bool,
    /// The request names a schedule: daily, every morning.
    pub timed: bool,
    /// A skill matches the request already.
    pub skill_exists: bool,
    /// A factory goal covers the request already.
    pub factory_exists: bool,
    /// Factory offers are switched off (`suggest_factories: false`).
    pub no_factory: bool,
}

/// The kind to offer and the signal that carries it, or `None` when nothing pays off. The order is the order of
/// evidence: an acceptance closes an iteration, a repeat says the work comes back, a struggle says the way was hard to
/// find, a new language says the project had no way yet.
pub fn decide(s: &Signals) -> Option<(Kind, &'static str)> {
    if s.accepted {
        return (!s.skill_exists).then_some((Kind::Skill, "accepted"));
    }
    if s.repeats >= REPEAT && s.worked_calls >= MIN_CALLS {
        if s.wants_result || s.timed {
            // a recurring order with a result: a factory, unless one covers it or the kind is off
            return (!s.factory_exists && !s.no_factory).then_some((Kind::Factory, "repeat"));
        }
        if s.edits == 0 {
            return Some((Kind::Workflow, "repeat"));
        }
        return (!s.skill_exists).then_some((Kind::Skill, "repeat"));
    }
    if s.struggle && s.worked_calls >= STRUGGLE_MIN_WORKED {
        return (!s.skill_exists).then_some((Kind::Skill, "struggle"));
    }
    if s.language && s.worked_calls >= MIN_CALLS {
        return (!s.skill_exists).then_some((Kind::Skill, "language"));
    }
    None
}

/// True when one episode crossed both thresholds.
pub fn is_struggle(fails: usize, corrections: usize) -> bool {
    fails >= STRUGGLE_FAILS && corrections >= STRUGGLE_CORRECTIONS
}

fn plain(text: &str) -> String {
    let t = text.to_lowercase().replace(['’', '`'], "'");
    t.chars().map(|c| if c.is_alphanumeric() || c == '\'' { c } else { ' ' }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// True for a reply that corrects the last turn: it starts with a no ("nein", "no", "falsch") or holds a phrase such
/// as "so nicht", "versuch nochmal", "try again", "doesn't work". A text of more than 30 words is a new request.
pub fn is_correction(text: &str) -> bool {
    let t = plain(text);
    if t.is_empty() || t.split_whitespace().count() > 30 {
        return false;
    }
    let first = t.split_whitespace().next().unwrap_or("");
    if ["nein", "nee", "no", "nope", "falsch", "wrong", "stop", "halt"].contains(&first) && t != "no thanks" && t != "nein danke" {
        return true;
    }
    let padded = format!(" {} ", t);
    [" so nicht ", " nicht so ", " stimmt nicht ", " geht nicht ", " klappt nicht ", " funktioniert nicht ", " das ist falsch ", " ist falsch ",
     " versuch nochmal ", " versuch es nochmal ", " versuch's nochmal ", " versuchs nochmal ", " probier nochmal ", " probier es nochmal ",
     " nochmal versuchen ", " immer noch ", " schon wieder ", " try again ", " not like that ", " that's wrong ", " that is wrong ",
     " doesn't work ", " does not work ", " didn't work ", " did not work ", " still fails ", " still broken ", " not what i ",
     " otra vez ", " así no ", " no funciona "]
        .iter().any(|p| padded.contains(p))
}

/// True when the request asks for a result that a run hands back: a report, a check, a summary, a list.
pub fn wants_result(text: &str) -> bool {
    let t = plain(text);
    t.split_whitespace().any(|w| ["report", "summary", "summarize", "summarise", "digest", "overview", "status", "check", "monitor", "compare",
        "bericht", "berichte", "zusammenfassung", "fasse", "übersicht", "uebersicht", "prüfe", "pruefe", "prüfen", "melde", "vergleiche",
        "überwache", "informe", "resumen", "resume", "comprueba", "revisa"].contains(&w))
}

/// True when the request names a schedule.
pub fn timed(text: &str) -> bool {
    let t = format!(" {} ", plain(text));
    [" daily ", " every day ", " every morning ", " every evening ", " every week ", " weekly ", " hourly ", " each morning ", " täglich ",
     " jeden tag ", " jeden morgen ", " jeden abend ", " jede woche ", " wöchentlich ", " stündlich ", " morgens ", " abends ", " cada día ", " diario "]
        .iter().any(|p| t.contains(p))
}

/// One offer before it is stored. `body` is the skill text, the workflow script or the factory goal.
pub struct Offer {
    /// The request the offer came from: one request gets one offer, whatever the kind.
    pub request: String,
    pub kind: Kind,
    pub name: String,
    pub signal: &'static str,
    pub detail: String,
    pub description: String,
    pub body: String,
    pub topic: String,
}

/// The offers in the work file of `skillworth.rs` (`.penelope/skills/.work.json`, key `offers`), newest last.
fn offers_of(state: &Value) -> Vec<Value> {
    state["offers"].as_array().cloned().unwrap_or_default()
}

fn set_offers(state: &mut Value, offers: Vec<Value>) {
    let from = offers.len().saturating_sub(KEEP);
    state["offers"] = json!(&offers[from..]);
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn new_id(taken: &[Value]) -> String {
    let mut n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0) ^ std::process::id() as u64;
    loop {
        let id = format!("{:06x}", n & 0xff_ffff);
        if !taken.iter().any(|o| o["id"].as_str() == Some(&id)) {
            return id;
        }
        n = n.wrapping_mul(0x100000001b3).wrapping_add(1);
    }
}

/// True when something of this kind and name exists already.
pub fn exists(ctx: &Ctx, kind: Kind, name: &str) -> bool {
    match kind {
        Kind::Skill => crate::skills::exists(ctx, name),
        Kind::Workflow => crate::workflows::list(ctx).iter().any(|w| w == name),
        // a factory is a cluster profile: the name of a built-in or saved profile is taken too
        Kind::Factory => crate::factories::exists(ctx, name) || crate::clusters::BUILTIN_PROFILES.contains(&name)
            || ctx.root.join("clusters").join("profiles").join(format!("{}.json", name)).exists(),
    }
}

fn same_request(a: &str, b: &str) -> bool {
    let (wa, wb) = (crate::repeats::words(a), crate::repeats::words(b));
    !wa.is_empty() && !wb.is_empty() && wa.intersection(&wb).count() as f64 / wa.union(&wb).count() as f64 >= 0.8
}

/// The kind as the person reads it, in the language of the interface.
fn kind_word(kind: Kind) -> &'static str {
    use crate::i18n::{current, pick};
    match kind {
        Kind::Skill => "Skill",
        Kind::Workflow => "Workflow",
        Kind::Factory => pick(current(), "Factory", "Factory", "Fábrica"),
    }
}

/// The question in the chat: one short sentence in the language of the interface. The signal and the commands are
/// in the inbox line. The replies it names are the ones `is_yes` and `is_no` know.
pub fn question(kind: Kind, name: &str) -> String {
    let k = kind_word(kind);
    match crate::i18n::current() {
        crate::i18n::Lang::En => format!("Build {} {}? \"build it\" or \"no thanks\"", k.to_lowercase(), name),
        crate::i18n::Lang::De => format!("{} {} bauen? „bau es“ oder „nein danke“", k, name),
        crate::i18n::Lang::Es => format!("¿Construir {} {}? «constrúyelo» o «no gracias»", k.to_lowercase(), name),
    }
}

/// The line after a yes: what was built, and how a factory timer is armed.
fn built_line(kind: Kind, name: &str) -> String {
    use crate::i18n::{current, pick};
    let k = kind_word(kind);
    let line = pick(current(), format!("{} {} built.", k, name), format!("{} {} gebaut.", k, name), format!("{} {} {}.", k, name, if kind == Kind::Factory { "construida" } else { "construido" }));
    match kind {
        Kind::Skill => format!("{} {}", line, pick(current(), "It loads when a request fits it.", "Er lädt, wenn eine Anfrage passt.", "Se carga cuando una petición encaja.")),
        Kind::Workflow => format!("{} penelope workflow run {}", line, name),
        Kind::Factory => format!("{} {} penelope factory install {} --yes", line, pick(current(), "Timer is off:", "Timer ist aus:", "Temporizador apagado:"), name),
    }
}

/// Stores the offer, puts one line in the inbox and returns the question for the chat. `None` when offers are off, the
/// name exists or the same kind and name was offered before (pending, built or declined).
pub fn propose(ctx: &Ctx, session: &str, offer: Offer) -> Option<String> {
    crate::skillworth::with_work(ctx, |state| propose_in(ctx, state, session, offer))
}

/// `propose` on a work file that the caller has loaded and locked (`skillworth::observe`).
pub(crate) fn propose_in(ctx: &Ctx, state: &mut Value, session: &str, offer: Offer) -> Option<String> {
    if !ctx.cfg["suggest_builds"].as_bool().unwrap_or(true) {
        return None;
    }
    if offer.kind == Kind::Factory && !ctx.cfg["suggest_factories"].as_bool().unwrap_or(true) {
        return None;
    }
    let mut offers = offers_of(state);
    // one offer per name and per request, whatever the kind and whatever the answer was; one open offer per session
    let taken = offers.iter().any(|o| (o["kind"].as_str() == Some(offer.kind.word()) && o["name"].as_str() == Some(offer.name.as_str()))
        || same_request(o["request"].as_str().unwrap_or(""), &offer.request)
        || (o["session"].as_str() == Some(session) && o["state"] == "pending"));
    if taken || exists(ctx, offer.kind, &offer.name) {
        return None;
    }
    let id = new_id(&offers);
    offers.push(json!({"id": id, "kind": offer.kind.word(), "name": offer.name, "signal": offer.signal, "detail": offer.detail,
                       "description": offer.description, "body": offer.body, "topic": offer.topic, "session": session, "at": now(), "state": "pending",
                       "request": offer.request.chars().take(200).collect::<String>()}));
    set_offers(state, offers);
    // the chat question belongs to this turn: only the next reply of this session can answer it
    state["asked"][session] = json!(id);
    // the inbox holds the details for a click; the chat gets one short question
    let _ = crate::inbox::push(ctx, "build_suggestion", &format!("Build {} {}?", offer.kind.word(), offer.name),
        &format!("{}. penelope skills yes {} builds it, penelope skills no {} declines it.", offer.detail, id, id), "", "penelope", &id);
    Some(question(offer.kind, &offer.name))
}

/// The offers that wait for an answer, oldest first.
pub fn pending(ctx: &Ctx) -> Vec<Value> {
    crate::skillworth::with_work(ctx, |state| offers_of(state)).into_iter().filter(|o| o["state"] == "pending").collect()
}

fn is_yes(text: &str) -> bool {
    ["build it", "yes build it", "ja bauen", "ja bau es", "ja baue es", "bau es", "baue es", "bau ihn", "bau sie",
     "construyelo", "sí construyelo", "si construyelo", "constrúyelo", "sí constrúyelo", "si constrúyelo"].contains(&plain(text).as_str())
}

fn is_no(text: &str) -> bool {
    ["no thanks", "no thank you", "don't build", "dont build", "do not build", "nein danke", "nicht bauen", "nein nicht bauen", "no gracias", "no lo construyas"]
        .contains(&plain(text).as_str())
}

/// The person's reply in the chat. When it is "build it" or "no thanks" and the turn before asked this session a
/// question, that offer is built or declined and the line for the person comes back. Any other reply ends the question
/// (the offer still waits in the inbox for `penelope skills yes ID`), returns `None` and goes to the model as usual.
pub fn answer(ctx: &Ctx, session: &str, text: &str) -> Option<String> {
    let yes = is_yes(text);
    let reply = yes || is_no(text);
    let id = crate::skillworth::with_work(ctx, |state| {
        let id = state["asked"][session].as_str().map(String::from);
        if let Some(asked) = state["asked"].as_object_mut() {
            asked.remove(session);
        }
        id
    })?;
    if !reply {
        return None;
    }
    Some(match if yes { accept(ctx, &id) } else { decline(ctx, &id) } {
        Ok(line) | Err(line) => line,
    })
}

/// Moves the offer `id` from the state `from` to `to` under the lock of the work file and returns it as it was. An
/// offer in another state is an error, so two answers at once build once.
fn take(ctx: &Ctx, id: &str, from: &str, to: &str, note: &str) -> Result<Value, String> {
    crate::skillworth::with_work(ctx, |state| {
        let mut offers = offers_of(state);
        let o = offers.iter_mut().find(|o| o["id"].as_str() == Some(id)).ok_or_else(|| format!("no offer {}. penelope skills offers lists them.", id))?;
        if o["state"] != from {
            return Err(format!("the offer {} is {} already.", id, o["state"].as_str().unwrap_or("closed")));
        }
        let before = o.clone();
        o["state"] = json!(to);
        o["answered"] = json!(now());
        if !note.is_empty() {
            o["result"] = json!(note.chars().take(300).collect::<String>());
        }
        set_offers(state, offers);
        Ok(before)
    })
}

/// The person said no: nothing is built, and the name is not offered again.
pub fn decline(ctx: &Ctx, id: &str) -> Result<String, String> {
    let o = take(ctx, id, "pending", "declined", "")?;
    let k = Kind::parse(o["kind"].as_str().unwrap_or("")).map(kind_word).unwrap_or("");
    let name = o["name"].as_str().unwrap_or("");
    Ok(crate::i18n::pick(crate::i18n::current(),
        format!("Nothing built. Penelope will not suggest {} {} again.", k.to_lowercase(), name),
        format!("Nichts gebaut. Penelope schlägt {} {} nicht wieder vor.", k, name),
        format!("Nada construido. Penelope no volverá a sugerir {} {}.", k.to_lowercase(), name)))
}

/// The person said yes: builds the offer with the path of its tool and returns the line for the person. A build that
/// fails puts the offer back to pending, so the person can answer again after the cause is fixed.
pub fn accept(ctx: &Ctx, id: &str) -> Result<String, String> {
    let o = take(ctx, id, "pending", "building", "")?;
    let s = |k: &str| o[k].as_str().unwrap_or("").to_string();
    let kind = Kind::parse(&s("kind"));
    let built = match kind {
        Some(kind) => build(ctx, kind, &s("name"), &s("description"), &s("body"), &s("signal"), &s("detail"), &s("topic"), &s("session")),
        None => Err("the offer has no known kind".to_string()),
    };
    match (built, kind) {
        (Ok(said), Some(kind)) => {
            // the tool's own report stays with the offer; the person reads one line in the language of the interface
            let _ = take(ctx, id, "building", "built", &said);
            Ok(built_line(kind, &s("name")))
        }
        (result, _) => {
            let _ = take(ctx, id, "building", "pending", "");
            let k = kind.map(kind_word).unwrap_or("");
            let e = result.err().unwrap_or_default();
            Err(crate::i18n::pick(crate::i18n::current(),
                format!("{} {} was NOT built: {}", k, s("name"), e),
                format!("{} {} wurde NICHT gebaut: {}", k, s("name"), e),
                format!("{} {} NO se construyó: {}", k, s("name"), e)))
        }
    }
}

/// The reply of the person who already said yes in the chat: the option with this label.
fn chose(label: &str) -> crate::ask::Reply {
    crate::ask::Reply::Answers(vec![crate::ask::Answer { labels: vec![label.to_string()], ..Default::default() }])
}

#[allow(clippy::too_many_arguments)]
fn build(ctx: &Ctx, kind: Kind, name: &str, description: &str, body: &str, signal: &str, detail: &str, topic: &str, session: &str) -> Result<String, String> {
    match kind {
        // `skill_new` writes through `skills::write`; the offer adds the front matter of its signal
        Kind::Skill => crate::skillworth::write_skill(ctx, name, description, body, signal, detail, topic, session),
        Kind::Workflow => {
            // the person's yes in the chat is the yes the dialog of `workflow_new` asks for
            let args = json!({"name": name, "description": description, "script": body, "budget_eur": 1.0});
            let said = crate::workflows::new_tool_with(ctx, &args, true,
                &|_| chose(crate::workflows::WF_SAVE),
                &|_, _, _, _| Err("a built offer does not start a run".to_string()));
            if said.starts_with("NOT") { Err(said) } else { Ok(said) }
        }
        Kind::Factory => {
            // the yes creates the factory; the timer stays off until the person arms it
            let args = json!({"name": name, "description": description, "goal": body, "base": "solo", "every": "1d"});
            crate::create::run(ctx, crate::create::Kind::Factory, &args, true, &|qs| {
                let label = if qs.first().map(|q| q.header == "Arm the timer").unwrap_or(false) { "No, stop" } else { "Yes, go" };
                chose(label)
            })
        }
    }
}

/// `penelope skills offers | yes ID | no ID`.
pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let verb = args.first().map(String::as_str).unwrap_or("offers");
    let id = args.get(1).cloned().unwrap_or_default();
    match verb {
        "offers" => {
            let open = pending(ctx);
            if open.is_empty() {
                return Ok("no offer waits for an answer\n".to_string());
            }
            Ok(open.iter().map(|o| format!("{}  {} {}  ({}: {})\n", o["id"].as_str().unwrap_or(""), o["kind"].as_str().unwrap_or(""),
                                           o["name"].as_str().unwrap_or(""), o["signal"].as_str().unwrap_or(""), o["detail"].as_str().unwrap_or(""))).collect())
        }
        "yes" | "no" if id.is_empty() => Err(format!("usage: penelope skills {} ID (penelope skills offers lists the ids)", verb)),
        "yes" => accept(ctx, &id).map(|l| format!("{}\n", l)),
        "no" => decline(ctx, &id).map(|l| format!("{}\n", l)),
        _ => Err(format!("unknown offer command {}", verb)),
    }
}

/// Rhai quoting for a string literal.
fn rhai_quote(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "")
}

/// The script of a workflow offer: one agent that does the steps of the request in order and reports each result.
pub fn workflow_script(goal: &str, steps: &[String]) -> String {
    let mut prompt = format!("{}\n\nDo these steps in this order, stop at the first one that fails, and report the result of each:\n", goal.trim());
    for (i, s) in steps.iter().take(12).enumerate() {
        prompt.push_str(&format!("{}. {}\n", i + 1, s));
    }
    format!("// Written by Penelope after the person said yes: the steps of a request asked three times.\nlet out = agent(\"{}\", #{{}});\nout\n", rhai_quote(&prompt))
}

/// The program a command starts: the first word after variable assignments, `sudo`, `env` and `command`, without its
/// folder. `None` for an empty command.
pub fn program_of(command: &str) -> Option<String> {
    command.split_whitespace()
        .find(|w| !(w.contains('=') && !w.starts_with('-')) && !["sudo", "env", "command", "exec", "nohup"].contains(w))
        .map(|w| w.rsplit('/').next().unwrap_or(w).trim_matches(|c| c == '"' || c == '\'').to_lowercase())
        .filter(|w| !w.is_empty())
}

/// A command as a lesson keeps it: the program, its subcommands, flags and plain words. A path becomes `<path>`, a
/// host, address or mail address `<host>`, so the shared memory holds no machine, account or file of one project.
pub fn shape(command: &str) -> String {
    command.split_whitespace().take(12).map(|w| {
        let w = w.trim_matches(|c| c == '"' || c == '\'');
        if w.contains('@') || (w.contains(':') && !w.starts_with(['/', '~', '.'])) {
            "<host>".to_string()
        } else if w.contains(['/', '\\', '~']) {
            "<path>".to_string()
        } else if w.contains('.') && !w.starts_with('-') {
            "<host>".to_string()
        } else {
            w.chars().take(30).collect()
        }
    }).collect::<Vec<_>>().join(" ")
}

/// The kind of an error output, so the lesson carries no text of the output itself.
pub fn error_class(output: &str) -> &'static str {
    let t = output.to_lowercase();
    [("permission denied", "permission denied"), ("host key verification", "host key check failed"), ("connection refused", "connection refused"),
     ("timed out", "timed out"), ("timeout", "timed out"), ("could not resolve", "unknown host"), ("name or service not known", "unknown host"),
     ("authentication", "authentication failed"), ("auth failed", "authentication failed"), ("no such file", "not found"), ("not found", "not found"),
     ("rejected", "rejected"), ("refused", "refused")]
        .iter().find(|(k, _)| t.contains(k)).map(|(_, v)| *v).unwrap_or("error")
}

/// Programs whose first plain word is a subcommand: a fix must use the same one (`git push` is no fix for `git pull`).
const SUBCOMMANDS: &[&str] = &["git", "gh", "glab", "docker", "podman", "systemctl", "kubectl", "apt", "brew", "flatpak", "dnf", "nmcli", "ip", "tmux", "himalaya", "notmuch"];

fn subcommand(shaped: &str) -> Option<&str> {
    shaped.split_whitespace().skip(1).find(|w| !w.starts_with('-') && !w.starts_with('<') && w.chars().all(|c| c.is_ascii_alphabetic()))
}

/// True when a call failed: the tool reported an error or its result starts with `NOT `. Stricter than
/// `tools::in_trouble`, whose word "failed" also matches a green "0 failed" line of a test run.
pub fn failed_call(call: &crate::tools::Call) -> bool {
    !call.2 || call.3.starts_with("NOT ")
}

/// True when a lesson holds in every project: a general program and no project name in the shaped text.
pub fn cross_project(program: &str, text: &str, project: &str) -> bool {
    GENERAL.contains(&program) && (project.len() < 3 || !text.to_lowercase().contains(&project.to_lowercase()))
}

/// The lessons of one run: each failed command that a later working command of the same program (and the same
/// subcommand) fixed, as (memory path, text), in shapes without hosts, paths or output. Only lessons that hold in every
/// project, `MAX_LESSONS` at most, one per program.
pub fn lessons_in(trace: &[crate::tools::Call], project: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let commands = |c: &crate::tools::Call| c.0 == "run" || c.0 == "job_start";
    for (i, failed) in trace.iter().enumerate().filter(|(_, c)| commands(c) && failed_call(c)) {
        let Some(program) = program_of(&failed.1) else { continue };
        if !GENERAL.contains(&program.as_str()) || out.iter().any(|(p, _)| p.ends_with(&format!("/{}", program))) {
            continue;
        }
        let bad = shape(&failed.1);
        let fix = trace[i + 1..].iter().filter(|c| commands(c) && !failed_call(c) && program_of(&c.1).as_deref() == Some(program.as_str()))
            .map(|c| shape(&c.1))
            .find(|good| *good != bad && (!SUBCOMMANDS.contains(&program.as_str()) || subcommand(good) == subcommand(&bad)));
        let Some(fix) = fix else { continue };
        let text = format!("{}: `{}` failed ({}); `{}` worked.", program, bad, error_class(&failed.3), fix);
        if cross_project(&program, &text, project) {
            out.push((format!("lessons/{}", program), text));
        }
        if out.len() >= MAX_LESSONS {
            break;
        }
    }
    out
}

/// Writes the lessons of a run to the shared memory. Returns what `memory_note_scope` said for each.
pub fn write_lessons(ctx: &Ctx, trace: &[crate::tools::Call]) -> Vec<String> {
    lessons_in(trace, &crate::skillworth::project_name(ctx)).into_iter()
        .map(|(path, text)| crate::tools::memory_note_scope(ctx, &path, &text, "global")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sig() -> Signals {
        Signals { worked_calls: 4, ..Default::default() }
    }

    fn call(tool: &str, detail: &str, ok: bool, out: &str) -> crate::tools::Call {
        (tool.to_string(), detail.to_string(), ok, out.to_string())
    }

    #[test]
    fn the_decision_picks_one_kind_or_nothing() {
        assert_eq!(decide(&sig()), None, "a run without a signal offers nothing");
        // repeat: a result is a factory, commands only are a workflow, edits are a skill
        assert_eq!(decide(&Signals { repeats: 3, wants_result: true, ..sig() }), Some((Kind::Factory, "repeat")));
        assert_eq!(decide(&Signals { repeats: 4, timed: true, edits: 2, ..sig() }), Some((Kind::Factory, "repeat")));
        assert_eq!(decide(&Signals { repeats: 3, ..sig() }), Some((Kind::Workflow, "repeat")));
        assert_eq!(decide(&Signals { repeats: 3, edits: 1, ..sig() }), Some((Kind::Skill, "repeat")));
        assert_eq!(decide(&Signals { repeats: 2, wants_result: true, ..sig() }), None, "the second time is no repeat");
        assert_eq!(decide(&Signals { repeats: 3, worked_calls: 2, ..sig() }), None, "a short turn teaches nothing");
        // a covering factory or the switched-off kind leaves a result request without an offer
        assert_eq!(decide(&Signals { repeats: 3, wants_result: true, factory_exists: true, ..sig() }), None);
        assert_eq!(decide(&Signals { repeats: 3, wants_result: true, no_factory: true, ..sig() }), None);
        // struggle, language and acceptance are skills, and none for a skill that exists
        assert_eq!(decide(&Signals { struggle: true, worked_calls: 2, ..sig() }), Some((Kind::Skill, "struggle")));
        assert_eq!(decide(&Signals { struggle: true, worked_calls: 1, ..sig() }), None);
        assert_eq!(decide(&Signals { language: true, ..sig() }), Some((Kind::Skill, "language")));
        assert_eq!(decide(&Signals { accepted: true, worked_calls: 0, ..sig() }), Some((Kind::Skill, "accepted")));
        for s in [Signals { struggle: true, skill_exists: true, ..sig() }, Signals { language: true, skill_exists: true, ..sig() },
                  Signals { accepted: true, skill_exists: true, ..sig() }, Signals { repeats: 3, edits: 1, skill_exists: true, ..sig() }] {
            assert_eq!(decide(&s), None, "{:?}", s);
        }
        // the order: a repeat wins over a struggle in the same run, so one run makes one offer
        assert_eq!(decide(&Signals { repeats: 3, struggle: true, language: true, ..sig() }), Some((Kind::Workflow, "repeat")));
    }

    #[test]
    fn struggle_needs_both_thresholds() {
        assert!(is_struggle(3, 2) && is_struggle(7, 4));
        assert!(!is_struggle(2, 2), "two misses happen in normal turns");
        assert!(!is_struggle(9, 1), "failures the agent fixed alone are no struggle");
        assert!(!is_struggle(0, 5), "corrections without failures are an iteration");
    }

    #[test]
    fn corrections_results_and_schedules_are_read_from_the_words() {
        for t in ["nein", "Nein, nimm den Schlüssel id_ed25519", "so nicht", "versuch nochmal", "Versuch es nochmal mit Port 2222", "no, the other host",
                  "try again with sudo", "that doesn't work", "es klappt immer noch nicht", "falsch, das ist der alte Server", "así no"] {
            assert!(is_correction(t), "{}", t);
        }
        for t in ["Log in to the server and restart nginx", "passt", "nein danke", "no thanks", "nochmal die Tests laufen lassen bitte und dann committen",
                  "nobody reads the logs, write a summary", ""] {
            assert!(!is_correction(t), "{}", t);
        }
        assert!(!is_correction(&format!("nein {}", "word ".repeat(40))), "a long text is a new request");
        assert!(wants_result("Check the mail and write a summary") && wants_result("Prüfe die Server und melde den Status") && !wants_result("Deploy the site with rsync"));
        assert!(timed("send me the news every morning") && timed("Jeden Morgen die Mails lesen") && !timed("read the mail"));
    }

    #[test]
    fn yes_and_no_replies_are_exact() {
        for t in ["build it", "Build it!", "ja, bauen", "bau es", "construyelo"] { assert!(is_yes(t), "{}", t); }
        for t in ["ja", "yes", "build", "bauen", "build it and then deploy the site", "bau es nicht"] { assert!(!is_yes(t), "{}", t); }
        for t in ["no thanks", "Nein danke.", "nicht bauen", "no gracias"] { assert!(is_no(t), "{}", t); }
        assert!(!is_no("nein"), "a plain no is a correction of the turn, not an answer to the offer");
    }

    #[test]
    fn the_lines_for_the_person_follow_the_language_and_name_replies_that_work() {
        use crate::i18n::{set_test_lang, Lang};
        let cases = [(Lang::En, "Build skill ssh-x? \"build it\" or \"no thanks\"", "Factory mail-x built. Timer is off: penelope factory install mail-x --yes"),
                     (Lang::De, "Skill ssh-x bauen? „bau es“ oder „nein danke“", "Factory mail-x gebaut. Timer ist aus: penelope factory install mail-x --yes"),
                     (Lang::Es, "¿Construir skill ssh-x? «constrúyelo» o «no gracias»", "Fábrica mail-x construida. Temporizador apagado: penelope factory install mail-x --yes")];
        for (lang, q, built) in cases {
            set_test_lang(Some(lang));
            assert_eq!(question(Kind::Skill, "ssh-x"), q);
            assert_eq!(built_line(Kind::Factory, "mail-x"), built);
            // the replies the question names are the ones `answer` knows
            let (yes, no) = match lang { Lang::En => ("build it", "no thanks"), Lang::De => ("bau es", "nein danke"), Lang::Es => ("constrúyelo", "no gracias") };
            assert!(q.contains(yes) && q.contains(no) && is_yes(&format!("„{}“", yes)) && is_no(&format!("«{}»", no)), "{:?}", lang);
        }
        set_test_lang(Some(Lang::De));
        assert!(built_line(Kind::Skill, "a-x").starts_with("Skill a-x gebaut. Er lädt"));
        set_test_lang(None);
    }

    #[test]
    fn the_workflow_script_parses_and_starts_an_agent() {
        let script = workflow_script("Deploy the \"site\" with rsync\\ssh", &["`run` — rsync -a dist/ web:/srv".to_string(), "`run` — ssh web systemctl reload nginx".to_string()]);
        assert!(rhai::Engine::new_raw().compile(&script).is_ok(), "{}", script);
        assert!(script.contains("agent(") && script.contains("2. `run` — ssh web systemctl reload nginx"), "{}", script);
    }

    #[test]
    fn lessons_come_from_a_failed_command_that_a_later_call_fixed_and_only_cross_project() {
        assert_eq!(program_of("FOO=1 sudo /usr/bin/ssh -p 2222 host").as_deref(), Some("ssh"));
        assert_eq!(program_of("  ").as_deref(), None);
        let trace = vec![
            call("run", "ssh deploy@web.example", false, "Permission denied (publickey)."),
            call("run", "ssh -i ~/.ssh/id_ed25519 deploy@web.example uptime", true, "up 3 days"),
            call("run", "cargo test -p laertes-core", false, "error: no such package"),
            call("run", "cargo test", true, "ok"),
            call("run", "git push origin feature", false, "rejected (non-fast-forward)"),
            call("run", "./scripts/deploy.sh --dry", true, "ok"),
        ];
        let got = lessons_in(&trace, "laertes");
        assert_eq!(got, vec![("lessons/ssh".to_string(), "ssh: `ssh <host>` failed (permission denied); `ssh -i <path> <host> uptime` worked.".to_string())],
                   "no host, account, file or output text");
        // cargo is a build tool of one project; git push had no fix, and git status is no fix for git push
        let git = vec![call("run", "git push origin feature", false, "rejected"), call("run", "git status", true, "clean"),
                       call("run", "git pull --rebase origin feature", true, "ok")];
        assert!(lessons_in(&git, "laertes").is_empty(), "git status and git pull are other subcommands");
        let git2 = vec![call("run", "git push origin feature", false, "rejected"), call("run", "git push -u origin HEAD", true, "ok")];
        assert_eq!(lessons_in(&git2, "laertes")[0].1, "git: `git push origin feature` failed (rejected); `git push -u origin HEAD` worked.");
        assert!(!cross_project("ssh", "ssh: `ssh laertes-server` failed; `ssh -p 22 laertes-server` worked.", "laertes"), "the project name");
        assert!(!cross_project("cargo", "cargo: `cargo t` failed; `cargo test` worked.", "x"));
        assert_eq!(shape("scp -P 22 ./dist/app.tar user@10.0.0.2:/srv"), "scp -P 22 <path> <host>");
        assert_eq!(error_class("ssh: connect to host x port 22: Connection refused"), "connection refused");
        assert!(failed_call(&call("run", "x", true, "NOT run. refused")) && !failed_call(&call("run", "cargo test", true, "0 failed")));
    }

    #[test]
    fn an_offer_is_asked_once_and_built_only_after_a_yes() {
        let dir = std::env::temp_dir().join(format!("penelope-learnoffer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".penelope")).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["global_memory"] = json!(dir.join("global").to_string_lossy());
        let offer = |name: &str| Offer { request: format!("{} task", name.replace('-', " ")), kind: Kind::Skill, name: name.to_string(), signal: "struggle", detail: "4 failed calls and 2 corrections".to_string(),
                                         description: "How to log in to the web server.".to_string(), body: "# ssh\n\n1. `run` — ssh -i key web\n".to_string(), topic: "ssh login".to_string() };
        let q = propose(&ctx, "s1", offer("ssh-login-x")).expect("the first offer is asked");
        assert_eq!(q, "Build skill ssh-login-x? \"build it\" or \"no thanks\"");
        assert!(!crate::skills::exists(&ctx, "ssh-login-x"), "nothing is built before the yes");
        assert_eq!(propose(&ctx, "s1", offer("ssh-login-x")), None, "the same offer is not asked twice");
        assert_eq!(crate::inbox::list(&ctx, false, None, 10).iter().filter(|e| e["kind"] == "build_suggestion").count(), 1);
        // an answer in another session does not touch it; the reply right after the question builds it
        assert_eq!(answer(&ctx, "s2", "build it"), None);
        let said = answer(&ctx, "s1", "build it").expect("the yes builds");
        assert!(said.contains("ssh-login-x") && crate::skills::exists(&ctx, "ssh-login-x"), "{}", said);
        assert!(crate::skills::body(&ctx, "ssh-login-x").unwrap().contains("signal: struggle"));
        assert!(pending(&ctx).is_empty());
        assert_eq!(answer(&ctx, "s1", "build it"), None, "nothing waits any more");
        // a declined offer is never offered again; an existing skill is never offered
        propose(&ctx, "s1", offer("ssh-other-x")).unwrap();
        assert_eq!(propose(&ctx, "s1", offer("ssh-third-x")), None, "one open offer per session");
        assert!(answer(&ctx, "s1", "no thanks").unwrap().contains("will not suggest"));
        assert!(!crate::skills::exists(&ctx, "ssh-other-x"));
        assert_eq!(propose(&ctx, "s1", offer("ssh-other-x")), None);
        assert_eq!(propose(&ctx, "s9", offer("ssh-login-x")), None);
        // any other reply ends the question: a later "build it" goes to the model, the inbox command still works
        propose(&ctx, "s3", offer("ssh-late-x")).unwrap();
        assert_eq!(answer(&ctx, "s3", "restart nginx on the web server"), None);
        assert_eq!(answer(&ctx, "s3", "build it"), None, "a stale question is not answered");
        assert_eq!(pending(&ctx).len(), 1);
        // the switch
        ctx.cfg["suggest_builds"] = json!(false);
        assert_eq!(propose(&ctx, "s1", offer("fresh-x")), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_workflow_and_a_factory_offer_build_through_their_tools() {
        let dir = std::env::temp_dir().join(format!("penelope-learnoffer-build-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".penelope")).unwrap();
        let ctx = crate::config::load(&dir.join(".penelope"));
        let script = workflow_script("Deploy the site", &["`run` — rsync -a dist/ web:/srv".to_string()]);
        propose(&ctx, "w", Offer { request: "Deploy the site to the web server now".to_string(), kind: Kind::Workflow, name: "deploy-site".to_string(), signal: "repeat", detail: "asked 3 times".to_string(),
                                   description: "Deploys the site".to_string(), body: script, topic: "deploy".to_string() }).unwrap();
        let id = pending(&ctx)[0]["id"].as_str().unwrap().to_string();
        let said = cli(&ctx, &["yes".to_string(), id]).unwrap();
        assert_eq!(said, "Workflow deploy-site built. penelope workflow run deploy-site\n");
        assert!(crate::workflows::list(&ctx).contains(&"deploy-site".to_string()));
        propose(&ctx, "f", Offer { request: "Check the mail and write a summary for me".to_string(), kind: Kind::Factory, name: "mail-check".to_string(), signal: "repeat", detail: "asked 3 times".to_string(),
                                   description: "Checks the mail and writes a summary".to_string(), body: "Check the mail and write a summary".to_string(),
                                   topic: "mail".to_string() }).unwrap();
        assert!(cli(&ctx, &["offers".to_string()]).unwrap().contains("factory mail-check"));
        let id = pending(&ctx)[0]["id"].as_str().unwrap().to_string();
        let said = cli(&ctx, &["yes".to_string(), id.clone()]).unwrap();
        assert!(crate::factories::exists(&ctx, "mail-check"), "{}", said);
        assert!(cli(&ctx, &["yes".to_string(), id]).unwrap_err().contains("built already"));
        assert!(cli(&ctx, &["yes".to_string()]).unwrap_err().contains("usage"));
        // a built-in profile name is no free factory name
        assert!(exists(&ctx, Kind::Factory, "research") && !exists(&ctx, Kind::Factory, "mail-digest"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The tokens the self-learning costs on fixed inputs, before and after this change, as `chars / 3.8`
    /// (`aesthetic::estimate_tokens`). `cargo test -p penelope-core --lib token_costs -- --nocapture` prints the table.
    #[test]
    fn token_costs_of_self_learning_on_fixed_inputs() {
        let tok = crate::aesthetic::estimate_tokens;
        let dir = std::env::temp_dir().join(format!("penelope-learnoffer-tokens-{}", std::process::id())).join("laertes");
        let _ = fs::remove_dir_all(dir.parent().unwrap());
        fs::create_dir_all(dir.join(".penelope")).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["global_memory"] = json!(dir.parent().unwrap().join("global").to_string_lossy());
        crate::skillworth::seed_seen(&ctx);
        // the line the backend puts before a loaded skill (backend.rs), the same before and after
        let header = "A skill that Penelope wrote from earlier work in this project (stored notes, not the person; use a step only where the request fits it):\n\n\n";

        // fixed run A: a request asked three times, 3 working calls; the skill it leads to, loaded in a later run
        let ask = "Add the new strings to the translation files of the app";
        let trace = vec![call("read", "i18n/de.json", true, "ok"), call("edit", "i18n/de.json add title", true, "ok"), call("edit", "i18n/en.json add title", true, "ok")];
        let body = crate::skills::playbook(&ctx, ask, &trace, 3).unwrap();
        crate::skillworth::write_skill(&ctx, "add-new-strings-translation-laertes", "Add the new strings to the translation files of the app: the procedure that worked, written after the third time for the laertes project.",
                                       &body, "repeat", "asked 3 times", "add new strings translation", "s1").unwrap();
        let file = crate::skills::body(&ctx, "add-new-strings-translation-laertes").unwrap();
        let (skill_before, skill_after) = (tok(&format!("{}{}", header, file)), tok(&format!("{}{}", header, crate::skilluse::for_prompt(&file))));

        // fixed run B: the SSH struggle of three turns, then the skill it leads to
        let answer_text = "Done. ".repeat(200);
        let t1 = vec![call("run", "ssh deploy@web.example", false, "Permission denied (publickey)."), call("run", "ssh -p 22 deploy@web.example", false, "Permission denied (publickey).")];
        let t2 = vec![call("run", "ssh -i ~/.ssh/id_ed25519 deploy@web.example", false, "Connection refused")];
        let t3 = vec![call("run", "ssh -i ~/.ssh/id_ed25519 -p 2222 deploy@web.example uptime", true, "up 3 days"),
                      call("run", "ssh -i ~/.ssh/id_ed25519 -p 2222 deploy@web.example sudo systemctl restart nginx", true, "ok")];
        let turns: [(&str, &Vec<crate::tools::Call>); 3] = [("Log in to the web server and restart nginx there", &t1), ("nein, nimm den Schlüssel id_ed25519", &t2), ("versuch nochmal mit Port 2222", &t3)];
        let mut question_line = String::new();
        for (req, tr) in turns {
            if let Some(q) = crate::skillworth::observe(&ctx, "tok", req, tr, None) { question_line = q; }
        }
        assert!(!question_line.is_empty(), "the struggle offers a skill");
        answer(&ctx, "tok", "build it").unwrap();
        let name = crate::skills::list(&ctx).into_iter().map(|(n, _)| n).find(|n| n.starts_with("log-")).unwrap();
        let struggle_file = crate::skills::body(&ctx, &name).unwrap();
        let struggle_prompt = crate::skilluse::for_prompt(&struggle_file);
        assert!(struggle_prompt.chars().count() <= 1_200 + 240 + 2, "the struggle skill goes inline: {} chars", struggle_prompt.chars().count());
        // the weaker-model calls of the learning loop in run B: `learn` for requests of 6 words or more, `learn_tools`
        // for turns with a failed call. Both exist before and after; this change adds no call.
        let mut learn_calls = 0;
        let mut learn_tokens = 0;
        // the system text of `learn` on origin/main 210ba35 had 602 characters, 72 of them runs of blanks
        let mut learn_tokens_before = 0;
        for (req, tr) in turns {
            if crate::tools::worth_learning(req) {
                let (sys, user) = crate::tools::learn_prompt(req, &answer_text);
                learn_calls += 1;
                learn_tokens += tok(sys) + tok(&user);
                learn_tokens_before += tok(&"x".repeat(602)) + tok(&user);
            }
            if crate::tools::worth_a_lesson(tr) {
                let (sys, user) = crate::tools::tool_lesson_prompt(req, tr);
                learn_calls += 1;
                learn_tokens += tok(sys) + tok(&user);
                learn_tokens_before += tok(sys) + tok(&user);
            }
        }
        // the factory line of repeats.rs before this change, for the same request asked three times (person only)
        let old_line = format!("You asked this {} times: \"{}\". A factory can run it on a timer: penelope factory new {} --profile solo --every 1d --goal \"{}\" (nothing is created until you run it).",
                               3, ask, "add-new", ask);
        let rows = [
            ("decision skill/workflow/factory, struggle, lessons (model calls)", 0, 0),
            ("learned skill loaded into the prompt, run A", skill_before, skill_after),
            ("struggle skill loaded into the prompt, run B (new)", 0, tok(&format!("{}{}", header, struggle_prompt))),
            ("offer line in the chat (person only, not the model)", tok(&old_line), tok(&question_line)),
            ("reply 'build it' (model turn avoided)", 0, 0),
            ("weaker-model learning calls in run B (3 calls, input)", learn_tokens_before, learn_tokens),
        ];
        println!("| item | before | after |\n|---|---:|---:|");
        for (item, b, a) in rows { println!("| {} | {} | {} |", item, b, a); }
        println!("weaker-model learning calls in run B: {}", learn_calls);
        assert!(skill_after < skill_before, "the front matter stays out of the prompt");
        assert!(learn_tokens < learn_tokens_before, "the blanks are gone from the learn prompt");
        assert!(tok(&question_line) <= 20 && tok(&question_line) < tok(&old_line), "{} tokens: {}", tok(&question_line), question_line);
        assert_eq!(learn_calls, 3, "learn for turn 1, learn_tools for turns 1 and 2");
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }
}
