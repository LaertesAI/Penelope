//! The live plan of one turn. It reads the events of the turn and sends `Event::Plan` with the whole state: every item
//! with its state, times, the tool that runs right now and the agents that work for it. Code only, no model call.
//!
//! A model that changes or runs things without calling `plan` gets a derived plan: the list in its request, else one item
//! per running step, else one item per agent. Derived items carry `derived: true`.

use crate::backend::Event;
use crate::config::Ctx;
use crate::i18n::{pick, Lang};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Changing or running calls without a plan after which code derives one.
const DERIVE_AT: usize = 3;
/// Items and agents a plan keeps.
const MAX_ITEMS: usize = 40;

/// What a call said about the agents it starts: the plan item (`step`) and, for `scouts`, the tasks.
#[derive(Clone, Default)]
struct Bind {
    step: String,
    tasks: Vec<String>,
}

#[derive(Clone, Default)]
struct Agent {
    id: String,
    name: String,
    kind: String,
    run_id: String,
    state: String,
    summary: String,
    tool: String,
    detail: String,
    started_at: u64,
    ended_at: u64,
}

#[derive(Clone, Default)]
struct Item {
    id: String,
    text: String,
    state: String,
    started_at: u64,
    ended_at: u64,
    derived: bool,
    /// The name of the whole plan, the same on every item.
    plan_title: String,
    /// The call a derived step item stands for, with its tool and argument.
    call: String,
    step_tool: String,
    step_detail: String,
    agents: Vec<Agent>,
}

impl Item {
    fn set_state(&mut self, state: &str, now: u64) {
        if self.state == state {
            return;
        }
        self.state = state.to_string();
        match state {
            "doing" => {
                if self.started_at == 0 { self.started_at = now; }
                self.ended_at = 0;
            }
            "done" | "failed" | "skipped" => self.ended_at = now,
            _ => self.ended_at = 0,
        }
    }

    fn open(&self) -> bool {
        self.state == "pending" || self.state == "doing"
    }

    fn busy(&self) -> bool {
        self.agents.iter().any(|a| a.state == "running")
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Derived {
    No,
    List,
    Steps,
    Agents,
}

pub struct Tracker {
    lang: Lang,
    items: Vec<Item>,
    derived: Derived,
    /// The model called `plan` in this turn: code derives nothing.
    planned: bool,
    /// The plan came from an earlier turn and the model has not changed it in this one.
    resumed: bool,
    /// The list items of the request.
    listed: Vec<String>,
    /// Calls that run now: id, tool, argument.
    running: Vec<(String, String, String)>,
    /// The changing or running calls of the turn so far, with their result once it came.
    changed: Vec<(String, String, String, Option<bool>)>,
    /// Agents that started before there is a plan.
    waiting: Vec<(Agent, Bind)>,
    binds: HashMap<String, Bind>,
    started_ms: u64,
}

/// The list items of a request (`- x`, `* x`, `1. x`, `2) x`), outside code blocks. Fewer than two are no list.
pub fn request_items(request: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut fenced = false;
    for line in request.lines() {
        let line = line.trim();
        if line.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let rest = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")).or_else(|| line.strip_prefix("• ")).or_else(|| {
            let digits = line.chars().take_while(char::is_ascii_digit).count();
            let tail = line.get(digits..)?;
            (1..=2).contains(&digits).then(|| tail.strip_prefix(". ").or_else(|| tail.strip_prefix(") "))).flatten()
        });
        let Some(rest) = rest else { continue };
        let rest = rest.trim().trim_start_matches("[ ]").trim_start_matches("[x]").trim();
        if !rest.is_empty() {
            out.push(crate::privacy::mask(rest).0.chars().take(120).collect());
        }
    }
    if out.len() < 2 { Vec::new() } else { out.into_iter().take(12).collect() }
}

/// A call that changes or runs something.
fn changes(tool: &str) -> bool {
    matches!(tool, "write" | "edit" | "multi_edit" | "run" | "job_start" | "undo" | "unzip" | "git_commit" | "pr_create" | "http_request"
        | "agent" | "agents_spawn" | "triangle_build" | "telemach_code" | "cluster_start" | "cluster_spawn" | "workflow_run"
        | "screen click" | "screen type" | "screen open" | "cursor")
}

/// Calls that are part of the harness and no work of the task.
fn silent(tool: &str) -> bool {
    matches!(tool, "plan" | "tool_describe" | "tool_call" | "gate" | "refine" | "clarify") || tool.eq_ignore_ascii_case("todowrite")
}

/// The words of a derived step item, for front ends that have no texts of their own.
pub fn step_text(lang: Lang, tool: &str, detail: &str) -> String {
    let d: String = detail.chars().take(80).collect();
    let (en, de, es) = match tool {
        "write" | "edit" | "multi_edit" => ("Changes", "Ändert", "Cambia"),
        "run" | "job_start" => ("Runs", "Führt aus:", "Ejecuta"),
        "agent" | "agents_spawn" => ("Starts agents", "Startet Agenten", "Inicia agentes"),
        _ => ("Step:", "Schritt:", "Paso:"),
    };
    let verb = pick(lang, en, de, es);
    let named = matches!(tool, "write" | "edit" | "multi_edit" | "run" | "job_start" | "agent" | "agents_spawn");
    let what = if named { d } else { format!("{} {}", tool, d) };
    format!("{} {}", verb, what).trim().to_string()
}

impl Tracker {
    pub fn new(ctx: &Ctx, request: &str) -> Tracker {
        Tracker {
            lang: crate::i18n::of(&ctx.cfg),
            items: Vec::new(),
            derived: Derived::No,
            planned: false,
            resumed: false,
            listed: request_items(request),
            running: Vec::new(),
            changed: Vec::new(),
            waiting: Vec::new(),
            binds: HashMap::new(),
            started_ms: crate::agentlive::now_ms(),
        }
    }

    /// The open plan of the chat (`plan::open_of_chat`) goes on in this turn and shows from its first moment. A request
    /// with a list of its own is new work.
    pub fn resume(&mut self, items: Option<Vec<Value>>) -> Option<Event> {
        let items = items.filter(|_| self.listed.is_empty())?;
        self.take_plan(&items, crate::agentlive::now_ms());
        self.resumed = true;
        for i in self.items.iter_mut().filter(|i| i.state != "doing") { (i.started_at, i.ended_at) = (0, 0); }          // it ran in another turn
        Some(self.plan_event())
    }

    /// The events to pass on for one event of the turn: the event itself (a `Bind` is kept here) and the new plan.
    pub fn see(&mut self, ctx: &Ctx, event: Event) -> Vec<Event> {
        let now = crate::agentlive::now_ms();
        let mut dirty = self.refresh(ctx, now);
        let mut out = Vec::new();
        match &event {
            Event::Bind { id, step, tasks } => {
                self.binds.insert(id.clone(), Bind { step: step.clone(), tasks: tasks.clone() });
            }
            Event::Plan(items) => {
                self.take_plan(items, now);
                dirty = true;
            }
            Event::ToolStart { id, name, detail } => {
                out.push(event.clone());
                if name == "plan" || name.eq_ignore_ascii_case("todowrite") {
                    self.planned = true;
                } else if !silent(name) {
                    self.running.push((id.clone(), name.clone(), detail.clone()));
                    if changes(name) {
                        self.changed.push((id.clone(), name.clone(), detail.clone(), None));
                        self.derive(now);
                    }
                    self.promote(now);
                    dirty |= !self.items.is_empty();
                }
            }
            Event::ToolEnd { id, ok, summary, .. } => {
                out.push(event.clone());
                let before = self.running.len();
                self.running.retain(|r| r.0 != *id);
                dirty |= before != self.running.len() && !self.items.is_empty();
                if let Some(c) = self.changed.iter_mut().find(|c| c.0 == *id) {
                    c.3 = Some(*ok);
                }
                if let Some(item) = self.items.iter_mut().find(|i| i.derived && i.call == *id) {
                    item.set_state(if *ok { "done" } else { "failed" }, now);
                    dirty = true;
                }
                // A message the core queued for a stored agent (a team Blob): it works on it from here on.
                if let Some(name) = ok.then(|| summary.strip_prefix("Queued for ")).flatten() {
                    let name: String = name.trim_start_matches('$').chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
                    if !name.is_empty() {
                        let agent = Agent { id: id.clone(), name, kind: "blob".into(), state: "running".into(), started_at: now, ..Agent::default() };
                        dirty |= self.add_agent(agent, Bind::default(), now);
                    }
                }
            }
            Event::Run { id, kind, title, phase, state, run_id, agent_name, targets, .. } => {
                out.push(event.clone());
                if matches!(kind.as_str(), "agent" | "scout" | "cluster") {
                    let bind = self.binds.get(id).cloned().unwrap_or_default();
                    // The end of the call that started an agent or a cluster in the background is not its end.
                    let background = state == "done" && ((kind == "agent" && phase.to_lowercase().contains("background")) || (kind == "cluster" && !targets.is_empty()));
                    let state = if background { "running" } else { state.as_str() };
                    let summary = if state == "running" { String::new() } else { phase.chars().take(160).collect() };
                    let names: Vec<(String, String)> = if kind == "scout" && !bind.tasks.is_empty() {
                        bind.tasks.iter().enumerate().map(|(n, t)| (format!("{}:{}", id, n + 1), t.clone())).collect()
                    } else {
                        let name = if !agent_name.is_empty() { agent_name.clone() } else if kind == "cluster" && !targets.is_empty() { targets.join(", ") } else { title.clone() };
                        vec![(id.clone(), name)]
                    };
                    for (agent_id, name) in names {
                        let agent = Agent {
                            id: agent_id,
                            name: name.chars().take(80).collect(),
                            kind: kind.clone(),
                            run_id: run_id.clone(),
                            state: state.to_string(),
                            summary: summary.clone(),
                            started_at: now,
                            ended_at: if state == "running" { 0 } else { now },
                            ..Agent::default()
                        };
                        dirty |= self.add_agent(agent, bind.clone(), now);
                    }
                }
            }
            _ => out.push(event.clone()),
        }
        if dirty && !self.items.is_empty() {
            out.push(self.plan_event());
        }
        out
    }

    /// The last state of the plan when the turn ends. An item whose agent still runs in the background stays in work.
    /// A plan of an earlier turn that nothing moved in this one leaves the screen: it stays in the turn it belongs to.
    pub fn finish(&mut self, ctx: &Ctx, ok: bool, stopped: bool) -> Option<Event> {
        let now = crate::agentlive::now_ms();
        self.refresh(ctx, now);
        self.running.clear();
        if self.resumed && self.items.iter().all(|i| i.agents.is_empty()) {
            return Some(Event::Plan(Vec::new()));
        }
        for item in &mut self.items {
            if item.state != "doing" || item.busy() {
                continue;
            }
            item.set_state(if ok { "done" } else if stopped { "pending" } else { "failed" }, now);
        }
        (!self.items.is_empty()).then(|| self.plan_event())
    }

    /// A plan of the model replaces what was there. Times and agents follow an item by its text or its id.
    fn take_plan(&mut self, items: &[Value], now: u64) {
        self.planned = true;
        self.resumed = false;
        self.derived = Derived::No;
        let mut old = std::mem::take(&mut self.items);
        for (n, v) in items.iter().take(MAX_ITEMS).enumerate() {
            let text = v["text"].as_str().unwrap_or("").to_string();
            let id = text.split_once(": ").map(|(p, _)| p).filter(|p| !p.is_empty() && p.len() <= 12 && !p.contains(' '))
                .map(str::to_string).unwrap_or_else(|| (n + 1).to_string());
            let found = old.iter().position(|o| o.text == text).or_else(|| old.iter().position(|o| !o.derived && o.id == id));
            let mut item = found.map(|i| old.remove(i)).unwrap_or_default();
            if item.derived {
                item = Item { agents: item.agents, ..Item::default() };
            }
            item.id = id;
            item.text = text;
            item.plan_title = v["plan_title"].as_str().unwrap_or("").to_string();
            let state = v["state"].as_str().unwrap_or("pending").to_string();
            item.set_state(&state, now);
            self.items.push(item);
        }
        let orphans: Vec<Agent> = old.into_iter().flat_map(|i| i.agents).collect();
        let waiting = std::mem::take(&mut self.waiting);
        if !self.running.is_empty() || !orphans.is_empty() || !waiting.is_empty() {
            self.promote(now);
        }
        for agent in orphans {
            self.add_agent(agent, Bind::default(), now);
        }
        for (agent, bind) in waiting {
            self.add_agent(agent, bind, now);
        }
    }

    /// The activity hangs on an item in work: with none in work, the first open one is taken.
    fn promote(&mut self, now: u64) {
        if self.items.iter().any(|i| i.state == "doing") {
            return;
        }
        if let Some(item) = self.items.iter_mut().find(|i| i.state == "pending") {
            item.set_state("doing", now);
        }
    }

    fn derived_item(&mut self, text: String, now: u64, state: &str) -> &mut Item {
        let mut item = Item { id: (self.items.len() + 1).to_string(), text, derived: true, ..Item::default() };
        item.set_state("pending", now);
        item.set_state(state, now);
        self.items.push(item);
        self.items.last_mut().expect("just pushed")
    }

    fn from_list(&mut self, now: u64) {
        self.derived = Derived::List;
        for text in self.listed.clone() {
            self.derived_item(text, now, "pending");
        }
        if let Some(first) = self.items.first_mut() {
            first.set_state("doing", now);
            first.started_at = self.started_ms;
        }
    }

    /// After the third changing call without a plan.
    fn derive(&mut self, now: u64) {
        if self.planned {
            return;
        }
        let calls: Vec<(String, String, String, Option<bool>)> = match self.derived {
            Derived::Steps => self.changed.last().cloned().into_iter().collect(),
            Derived::No if self.items.is_empty() && self.changed.len() >= DERIVE_AT => {
                if !self.listed.is_empty() {
                    self.from_list(now);
                    self.seat_waiting(now);
                    return;
                }
                self.derived = Derived::Steps;
                self.changed.clone()
            }
            _ => return,
        };
        for (id, tool, detail, ok) in calls {
            if self.items.len() >= MAX_ITEMS {
                break;
            }
            let state = match ok { Some(true) => "done", Some(false) => "failed", None => "doing" };
            let text = step_text(self.lang, &tool, &detail);
            let item = self.derived_item(text, now, state);
            item.call = id;
            item.step_tool = tool;
            item.step_detail = detail;
        }
        self.seat_waiting(now);
    }

    fn seat_waiting(&mut self, now: u64) {
        for (agent, bind) in std::mem::take(&mut self.waiting) {
            self.add_agent(agent, bind, now);
        }
    }

    /// Where an agent works: the item the call named (`step`: id, number or text), else the item in work.
    fn item_for(&mut self, step: &str, now: u64) -> usize {
        let step = step.trim().to_lowercase();
        if !step.is_empty() {
            let named = self.items.iter().position(|i| i.id.to_lowercase() == step)
                .or_else(|| self.items.iter().position(|i| i.text.to_lowercase() == step))
                .or_else(|| step.parse::<usize>().ok().filter(|n| (1..=self.items.len()).contains(n)).map(|n| n - 1));
            if let Some(i) = named {
                return i;
            }
        }
        self.promote(now);
        self.items.iter().position(|i| i.state == "doing").unwrap_or(self.items.len().saturating_sub(1))
    }

    fn add_agent(&mut self, agent: Agent, bind: Bind, now: u64) -> bool {
        for item in &mut self.items {
            if let Some(a) = item.agents.iter_mut().find(|a| a.id == agent.id) {
                if !agent.run_id.is_empty() { a.run_id = agent.run_id.clone(); }
                if !agent.summary.is_empty() { a.summary = agent.summary.clone(); }
                if a.state == "running" && agent.state != "running" { a.ended_at = now; }
                a.state = agent.state;
                self.close_agent_items(now);
                return true;
            }
        }
        if self.items.is_empty() {
            self.waiting.retain(|(a, _)| a.id != agent.id);
            self.waiting.push((agent, bind));
            // Two agents side by side are work worth showing, also without a plan.
            if self.planned || self.waiting.len() < 2 {
                return false;
            }
            if self.listed.is_empty() {
                self.derived = Derived::Agents;
            } else {
                self.from_list(now);
            }
            for (agent, bind) in std::mem::take(&mut self.waiting) {
                self.seat(agent, bind, now);
            }
            return true;
        }
        self.seat(agent, bind, now);
        true
    }

    fn seat(&mut self, agent: Agent, bind: Bind, now: u64) {
        let i = if self.derived == Derived::Agents && bind.step.is_empty() {
            let text = agent.name.clone();
            self.derived_item(text, now, "doing");
            self.items.len() - 1
        } else {
            self.item_for(&bind.step, now)
        };
        if agent.state == "running" && matches!(self.items[i].state.as_str(), "pending" | "done") {
            self.items[i].set_state("doing", now);
        }
        if self.items[i].agents.len() < MAX_ITEMS {
            self.items[i].agents.push(agent);
        }
        self.close_agent_items(now);
    }

    /// A derived item that stands for one agent ends with it.
    fn close_agent_items(&mut self, now: u64) {
        if self.derived != Derived::Agents {
            return;
        }
        for item in self.items.iter_mut().filter(|i| i.open() && !i.agents.is_empty() && !i.busy()) {
            let failed = item.agents.iter().any(|a| a.state == "failed");
            item.set_state(if failed { "failed" } else { "done" }, now);
        }
    }

    /// What the running agents do now, from their journals.
    fn refresh(&mut self, ctx: &Ctx, now: u64) -> bool {
        let mut dirty = false;
        let since = self.started_ms.saturating_sub(5_000);
        for a in self.items.iter_mut().flat_map(|i| i.agents.iter_mut()).filter(|a| a.state == "running" && matches!(a.kind.as_str(), "agent" | "scout")) {
            let key = if a.run_id.is_empty() { &a.id } else { &a.run_id };
            let run = crate::agentlive::read(ctx, key);
            if run["found"] != true || run["started_at"].as_u64().unwrap_or(0) < since {
                continue;
            }
            let step = run["steps"].as_array().and_then(|s| s.iter().rev().find(|x| x["tool"].as_str().is_some_and(|t| !t.is_empty())));
            let (tool, detail) = step.map(|s| (s["tool"].as_str().unwrap_or("").to_string(), s["detail"].as_str().unwrap_or("").chars().take(120).collect::<String>())).unwrap_or_default();
            let state = match run["state"].as_str().unwrap_or("running") {
                "running" => "running",
                "done" | "validated" | "merged" => "done",
                _ => "failed",
            };
            if a.tool != tool || a.detail != detail || a.state != state {
                dirty = true;
                a.tool = tool;
                a.detail = detail;
                a.state = state.to_string();
                if state != "running" {
                    a.ended_at = run["ended_at"].as_u64().filter(|t| *t > 0).unwrap_or(now);
                    a.summary = run["report"].as_str().unwrap_or("").lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(160).collect();
                }
            }
        }
        if dirty {
            self.close_agent_items(now);
        }
        dirty
    }

    fn plan_event(&self) -> Event {
        let now = self.running.last();
        let items = self.items.iter().map(|i| {
            let mut v = json!({"id": i.id, "text": i.text, "state": i.state});
            let o = v.as_object_mut().expect("an object");
            if i.started_at > 0 { o.insert("started_at".into(), json!(i.started_at)); }
            if i.ended_at > 0 { o.insert("ended_at".into(), json!(i.ended_at)); }
            if i.derived { o.insert("derived".into(), json!(true)); }
            if !i.plan_title.is_empty() { o.insert("plan_title".into(), json!(i.plan_title)); }
            if !i.step_tool.is_empty() {
                o.insert("step_tool".into(), json!(i.step_tool));
                o.insert("step_detail".into(), json!(i.step_detail));
            }
            // The running call shows on the item in work; a derived step item shows its own call.
            let mine = if i.derived && !i.call.is_empty() {
                self.running.iter().find(|r| r.0 == i.call)
            } else if i.state == "doing" {
                now.filter(|_| self.items.iter().find(|x| x.state == "doing").is_some_and(|x| x.id == i.id))
            } else {
                None
            };
            if let Some((_, tool, detail)) = mine {
                o.insert("now".into(), json!({"tool": tool, "detail": detail}));
            }
            if !i.agents.is_empty() {
                o.insert("agents".into(), Value::Array(i.agents.iter().map(agent_json).collect()));
            }
            v
        }).collect();
        Event::Plan(items)
    }
}

fn agent_json(a: &Agent) -> Value {
    let mut v = json!({"id": a.id, "name": a.name, "kind": a.kind, "state": a.state, "started_at": a.started_at});
    let o = v.as_object_mut().expect("an object");
    for (k, s) in [("run_id", &a.run_id), ("summary", &a.summary), ("tool", &a.tool), ("detail", &a.detail)] {
        if !s.is_empty() { o.insert(k.into(), json!(s)); }
    }
    if a.ended_at > 0 { o.insert("ended_at".into(), json!(a.ended_at)); }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(name: &str) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-turnplan-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        Ctx { root, cfg: json!({"language": "en"}) }
    }

    struct Run { ctx: Ctx, t: Tracker, plan: Vec<Value> }

    impl Run {
        fn new(name: &str, request: &str) -> Run {
            let ctx = ctx(name);
            let t = Tracker::new(&ctx, request);
            Run { ctx, t, plan: Vec::new() }
        }
        fn see(&mut self, e: Event) {
            for out in self.t.see(&self.ctx, e) {
                if let Event::Plan(items) = out { self.plan = items; }
            }
        }
        fn start(&mut self, id: &str, name: &str, detail: &str) {
            self.see(Event::ToolStart { id: id.into(), name: name.into(), detail: detail.into() });
        }
        fn end(&mut self, id: &str, ok: bool, summary: &str) {
            self.see(Event::ToolEnd { id: id.into(), ok, summary: summary.into(), path: None, added: None, removed: None, diff: None });
        }
        fn agent(&mut self, id: &str, name: &str, state: &str, phase: &str) {
            self.see(Event::Run { id: id.into(), kind: "agent".into(), title: name.into(), phase: phase.into(), done: 0, total: 1, eur: 0.0,
                                  state: state.into(), targets: Vec::new(), model: String::new(), provider: String::new(), run_id: String::new(), role: String::new(), agent_name: name.into() });
        }
        fn states(&self) -> Vec<String> {
            self.plan.iter().map(|i| i["state"].as_str().unwrap_or("").to_string()).collect()
        }
        fn finish(&mut self, ok: bool, stopped: bool) {
            if let Some(Event::Plan(items)) = self.t.finish(&self.ctx, ok, stopped) { self.plan = items; }
        }
    }

    fn model_plan(states: &[(&str, &str)]) -> Event {
        Event::Plan(states.iter().map(|(t, s)| json!({"text": t, "state": s})).collect())
    }

    #[test]
    fn the_first_open_item_takes_the_activity_when_none_is_in_work() {
        let mut r = Run::new("promote", "do it");
        r.see(model_plan(&[("read", "done"), ("fix", "pending"), ("test", "pending")]));
        assert_eq!(r.states(), ["done", "pending", "pending"], "nothing runs yet");
        r.start("1", "run", "cargo test");
        assert_eq!(r.states(), ["done", "doing", "pending"]);
        assert_eq!(r.plan[1]["now"], json!({"tool": "run", "detail": "cargo test"}));
        assert!(r.plan[1]["started_at"].as_u64().unwrap() > 0);
        r.end("1", true, "ok");
        assert!(r.plan[1]["now"].is_null());
        r.finish(true, false);
        assert_eq!(r.states(), ["done", "done", "pending"], "an item never worked on stays open");
    }

    #[test]
    fn times_stay_when_the_model_sends_the_next_state() {
        let mut r = Run::new("times", "do it");
        r.see(model_plan(&[("a", "doing"), ("b", "pending")]));
        let began = r.plan[0]["started_at"].clone();
        r.see(model_plan(&[("a", "done"), ("b", "doing")]));
        assert_eq!(r.plan[0]["started_at"], began);
        assert!(r.plan[0]["ended_at"].as_u64().is_some());
        r.finish(false, true);
        assert_eq!(r.states(), ["done", "pending"], "a stopped turn claims nothing");
    }

    #[test]
    fn three_changing_calls_without_a_plan_make_one_from_the_steps() {
        let mut r = Run::new("steps", "fix the bug");
        r.start("0", "read", "a.rs");
        r.end("0", true, "");
        r.start("1", "edit", "a.rs");
        r.end("1", true, "");
        r.start("2", "run", "cargo test");
        r.end("2", false, "exit 1");
        assert!(r.plan.is_empty(), "two changing calls and a read are no plan yet: {:?}", r.plan);
        r.start("3", "edit", "b.rs");
        assert_eq!(r.states(), ["done", "failed", "doing"]);
        assert!(r.plan.iter().all(|i| i["derived"] == true));
        assert_eq!(r.plan[2]["text"], "Changes b.rs");
        assert_eq!(r.plan[2]["now"]["detail"], "b.rs");
        r.end("3", true, "");
        r.start("4", "run", "cargo test");
        assert_eq!(r.states(), ["done", "failed", "done", "doing"]);
    }

    #[test]
    fn a_request_with_a_list_gives_the_derived_items() {
        let mut r = Run::new("list", "Please:\n1. add the flag\n2) write the test\n- update docs\n```\n- not this\n```");
        for n in ["1", "2", "3"] { r.start(n, "edit", "a.rs"); r.end(n, true, ""); }
        let texts: Vec<&str> = r.plan.iter().filter_map(|i| i["text"].as_str()).collect();
        assert_eq!(texts, ["add the flag", "write the test", "update docs"]);
        assert_eq!(r.states(), ["doing", "pending", "pending"]);
        r.see(model_plan(&[("own plan", "doing")]));
        assert_eq!(r.plan.len(), 1, "the plan of the model replaces the derived one");
        assert!(r.plan[0]["derived"].is_null());
    }

    #[test]
    fn an_open_plan_of_the_chat_shows_from_the_start_and_leaves_when_nothing_moved_it() {
        let open = || Some(vec![json!({"text": "a: read", "state": "done"}), json!({"text": "b: write", "state": "doing"}), json!({"text": "c: test", "state": "pending"})]);
        let mut r = Run::new("resume", "go on");
        let Some(Event::Plan(first)) = r.t.resume(open()) else { panic!("no plan") };
        assert_eq!((first.len(), &first[0]["state"], &first[1]["state"]), (3, &json!("done"), &json!("doing")));
        assert!(first[0]["ended_at"].is_null(), "the step ran in another turn");
        for n in ["1", "2", "3", "4"] { r.start(n, "run", "ls"); }
        assert_eq!(r.plan.len(), 3, "no list of commands in place of the plan");
        assert_eq!(r.plan[1]["now"]["tool"], "run");
        r.finish(true, false);
        assert!(r.plan.is_empty(), "nothing moved it: it stays with its own turn");
        let mut r = Run::new("resume-moved", "go on");
        r.t.resume(open());
        r.see(model_plan(&[("a: read", "done"), ("b: write", "done"), ("c: test", "doing")]));
        r.finish(false, true);
        assert_eq!(r.states(), ["done", "done", "pending"]);
        assert!(Run::new("resume-none", "x").t.resume(None).is_none());
        assert!(Run::new("resume-list", "- fix the bar\n- add a test").t.resume(open()).is_none(), "a list of its own is new work");
    }

    #[test]
    fn a_plan_call_stops_the_derived_plan_and_reading_alone_makes_none() {
        let mut r = Run::new("planned", "x");
        r.start("p", "plan", "");
        for n in ["1", "2", "3", "4"] { r.start(n, "edit", "a.rs"); }
        assert!(r.plan.is_empty());
        let mut r = Run::new("reads", "x");
        for n in ["1", "2", "3", "4", "5"] { r.start(n, "read", "a.rs"); }
        assert!(r.plan.is_empty());
    }

    #[test]
    fn agents_hang_on_the_item_in_work_or_on_the_named_step() {
        let mut r = Run::new("agents", "x");
        r.see(model_plan(&[("S1: core", "doing"), ("S2: ui", "pending"), ("S3: docs", "pending")]));
        r.see(Event::Bind { id: "c:2".into(), step: "S2".into(), tasks: Vec::new() });
        r.agent("c:1", "core", "running", "running");
        r.agent("c:2", "ui", "running", "running");
        assert_eq!(r.states(), ["doing", "doing", "pending"], "one item in work per agent");
        assert_eq!(r.plan[0]["agents"][0]["name"], "core");
        assert_eq!(r.plan[1]["agents"][0]["name"], "ui");
        r.agent("c:1", "core", "done", "Started subagent 'core' in background");
        assert_eq!(r.plan[0]["agents"][0]["state"], "running", "the start in the background is not the end");
        r.agent("c:2", "ui", "failed", "no key");
        assert_eq!(r.plan[1]["agents"][0]["state"], "failed");
        assert_eq!(r.plan[1]["agents"][0]["summary"], "no key");
        r.finish(true, false);
        assert_eq!(r.states(), ["doing", "done", "pending"], "the item of a running agent stays in work");
    }

    #[test]
    fn two_agents_without_a_plan_get_an_item_each_and_one_does_not() {
        let mut r = Run::new("own", "x");
        r.agent("a", "one", "running", "running");
        assert!(r.plan.is_empty());
        r.agent("b", "two", "running", "running");
        assert_eq!(r.states(), ["doing", "doing"]);
        r.agent("a", "one", "done", "all good");
        assert_eq!(r.states(), ["done", "doing"]);
    }

    #[test]
    fn a_queued_message_puts_the_blob_on_the_item() {
        let mut r = Run::new("blob", "x");
        r.see(model_plan(&[("ask the reviewer", "doing")]));
        r.start("s", "agent_send", "$rex");
        r.end("s", true, "Queued for $rex: it answers later");
        assert_eq!(r.plan[0]["agents"][0]["name"], "rex");
        assert_eq!(r.plan[0]["agents"][0]["kind"], "blob");
    }

    #[test]
    fn a_running_agent_shows_the_last_call_of_its_journal() {
        let mut r = Run::new("journal", "x");
        r.see(model_plan(&[("a", "doing")]));
        r.agent("j", "core", "running", "running");
        let folder = crate::agentlive::dir(&r.ctx);
        std::fs::create_dir_all(&folder).unwrap();
        let run = format!("core-{}", crate::agentlive::now_ms());
        let lines = [json!({"type": "start", "t": crate::agentlive::now_ms(), "pid": std::process::id(), "agent": "core"}),
                     json!({"type": "step", "id": "1", "tool": "read", "detail": "core/src/plan.rs"})];
        std::fs::write(folder.join(format!("{}.jsonl", run)), lines.map(|l| l.to_string()).join("\n")).unwrap();
        r.t.items[0].agents[0].run_id = run;
        r.start("1", "run", "ls");
        assert_eq!(r.plan[0]["agents"][0]["detail"], "core/src/plan.rs");
        let _ = std::fs::remove_dir_all(&r.ctx.root);
    }
}
