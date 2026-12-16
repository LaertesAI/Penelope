//! Run cards: one card per scout, agent, hand-off, cluster, workflow or factory that runs for this chat.
//!
//! A card comes from two places. `Event::Run` of the turn creates and updates the cards of the helpers a turn
//! starts. A cluster, a workflow or a factory goes on in the background after its tool call returned, so
//! `api::run_cards` is polled every 3 seconds while one of them runs, and only then.

use super::{art, App, Item};
use super::view::{bold, fg};
use ratatui::text::{Line, Span};
use serde_json::Value;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct RunCard {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub phase: String,
    pub done: u32,
    pub total: u32,
    pub eur: f64,
    /// `running`, `done`, `failed` or `stopped`.
    pub state: String,
    /// True when the card came from the poll of the background runs, false when the turn made it.
    pub background: bool,
    /// The background runs this turn card started (cluster ids, workflow name); see `Event::Run`.
    pub targets: Vec<String>,
}

/// How often the background runs are read while one of them runs.
pub const POLL: Duration = Duration::from_secs(3);

/// The kinds that go on in the background and are read from `api::run_cards`.
pub fn is_background(kind: &str) -> bool {
    matches!(kind, "cluster" | "workflow" | "factory")
}

/// The kinds a key or `/stop` can stop: a cluster and a workflow.
pub fn is_stoppable(kind: &str) -> bool {
    matches!(kind, "cluster" | "workflow")
}

pub fn icon(kind: &str) -> &'static str {
    match kind {
        "scout" => "◇",
        "agent" => "◈",
        "hand_off" => "⇄",
        "cluster" => "❖",
        "workflow" => "≋",
        "factory" => "⚙",
        _ => "◆",
    }
}

fn state_colour(state: &str) -> art::Rgb {
    match state {
        "running" => art::CLAY,
        "done" => art::SEA,
        "failed" => art::RED,
        _ => art::ASH,
    }
}

/// The cards of one `run_cards` answer.
pub fn cards_from(v: &Value) -> Vec<RunCard> {
    v["runs"].as_array().map(|a| a.iter().map(|r| RunCard {
        id: r["id"].as_str().unwrap_or("").to_string(),
        kind: r["kind"].as_str().unwrap_or("").to_string(),
        title: r["title"].as_str().unwrap_or("").to_string(),
        phase: r["phase"].as_str().unwrap_or("").to_string(),
        done: r["done"].as_u64().unwrap_or(0) as u32,
        total: r["total"].as_u64().unwrap_or(0) as u32,
        eur: r["eur"].as_f64().unwrap_or(0.0),
        state: r["state"].as_str().unwrap_or("running").to_string(),
        background: true,
        targets: Vec::new(),
    }).filter(|c| !c.id.is_empty()).collect()).unwrap_or_default()
}

/// The bar of a card: `total` parts, `done` of them filled. A card without parts shows an empty bar.
pub fn bar(done: u32, total: u32, width: usize) -> String {
    let filled = if total == 0 { 0 } else { ((done.min(total) as usize) * width) / total as usize };
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

/// The transcript lines of a card: two lines while it runs (title, then bar), one line when it ended.
pub fn lines(card: &RunCard, selected: bool, spin: &str, w: usize) -> Vec<Line<'static>> {
    let colour = state_colour(&card.state);
    let mark = if selected { "▸ " } else { "  " };
    let head = format!("{} {:<8}", icon(&card.kind), card.kind);
    let room = w.saturating_sub(super::text::width(&head) + 10);
    let counts = if card.total > 0 { format!("{}/{}", card.done, card.total) } else { String::new() };
    let cost = format!("{:.2} EUR", card.eur);
    if card.state == "running" {
        let mut out = vec![Line::from(vec![Span::styled(mark, fg(art::CLAY)), Span::styled(spin.to_string(), fg(colour)), Span::raw(" "),
                                           Span::styled(head, bold(art::PAPER)), Span::raw(" "), Span::styled(super::text::clip(&card.title, room), fg(art::ASH))])];
        let phase = super::text::clip(&card.phase, w.saturating_sub(40).max(8));
        let phase_tail = if phase.trim().is_empty() { String::new() } else { format!(" · {}", phase) };
        out.push(Line::from(vec![Span::raw("      "), Span::styled(bar(card.done, card.total, 14), fg(colour)), Span::raw(" "),
                                 Span::styled(format!("{:>5}", counts), fg(art::PAPER)), Span::styled(format!(" · {}", cost), fg(art::ASH)),
                                 Span::styled(phase_tail, fg(art::DIM))]));
        out
    } else {
        let tail = format!("{} · {}{}", card.state, if counts.is_empty() { String::new() } else { format!("{} · ", counts) }, cost);
        let room = w.saturating_sub(super::text::width(&head) + super::text::width(&tail) + 10);
        vec![Line::from(vec![Span::styled(mark, fg(art::CLAY)), Span::styled("●", fg(colour)), Span::raw(" "), Span::styled(head, bold(art::PAPER)), Span::raw(" "),
                             Span::styled(super::text::clip(&card.title, room), fg(art::ASH)), Span::styled(format!("  {}", tail), fg(colour))])]
    }
}

impl App {
    /// Updates the card with this id, or adds it at the end of the transcript when `create` is set.
    pub(super) fn upsert_run(&mut self, card: RunCard, create: bool) {
        for item in self.items.iter_mut().rev() {
            if let Item::Run(c) = item {
                if c.id == card.id {
                    let background = c.background || card.background;
                    *c = card;
                    c.background = background;
                    return;
                }
            }
        }
        if create {
            self.streaming = false;
            self.items.push(Item::Run(card));
            self.scroll = 0;
        }
    }

    /// The cards of the transcript that run now.
    pub(super) fn running_cards(&self) -> Vec<&RunCard> {
        self.items.iter().filter_map(|i| if let Item::Run(c) = i { Some(c) } else { None }).filter(|c| c.state == "running").collect()
    }

    /// True while a cluster, a workflow or a factory runs: a card says so, or the count of working clusters does.
    fn background_runs(&self) -> bool {
        self.side.clusters > 0 || self.running_cards().iter().any(|c| is_background(&c.kind))
    }

    /// The poll of the drawing loop: reads `api::run_cards` every 3 seconds while a background run exists.
    pub(super) fn poll_runs(&mut self) {
        if self.run_poll.elapsed() >= POLL && self.background_runs() {
            self.poll_runs_now();
        }
    }

    /// Reads the run cards and brings the cards of the transcript up to date. A running background run without a card
    /// gets one; an ended run only updates a card that is there. A card whose run vanished from the list is closed.
    pub(super) fn poll_runs_now(&mut self) {
        self.run_poll = Instant::now();
        let rows = cards_from(&penelope_core::api::run_cards(&self.ctx));
        self.side.run_rows = rows.clone();
        let started_turn = self.items.iter().rposition(|i| matches!(i, Item::User(_))).map(|i| i + 1).unwrap_or(0);
        for card in &rows {
            let known = self.items.iter().any(|i| matches!(i, Item::Run(c) if c.id == card.id));
            if !known && (card.state != "running" || self.streaming) {
                continue;
            }
            if !known {
                // The tool call of this turn that started the run left a finished card of the same kind. The
                // background card replaces it.
                // The card names its runs in `targets`; a card without targets falls back to the same kind.
                let named = |c: &RunCard| c.targets.iter().any(|t| *t == card.id || (card.kind == "workflow" && *t == card.title));
                let at = self.items[started_turn..].iter().rposition(|i| matches!(i, Item::Run(c) if !c.background && c.state == "done" && named(c)))
                    .or_else(|| self.items[started_turn..].iter().rposition(|i| matches!(i, Item::Run(c) if !c.background && c.targets.is_empty() && c.kind == card.kind && c.state == "done")));
                if let Some(at) = at {
                    self.items.remove(started_turn + at);
                }
            }
            self.upsert_run(card.clone(), true);
        }
        for item in self.items.iter_mut() {
            if let Item::Run(c) = item {
                if c.background && c.state == "running" && !rows.iter().any(|r| r.id == c.id) {
                    c.state = "stopped".to_string();
                    c.phase = "no longer listed".to_string();
                }
            }
        }
        if self.run_sel.as_ref().map(|id| !self.running_cards().iter().any(|c| &c.id == id)).unwrap_or(false) {
            self.run_sel = None;
        }
    }

    /// A turn that ended closes the helper cards it left running.
    pub(super) fn close_turn_cards(&mut self, failed: bool) {
        for item in self.items.iter_mut() {
            if let Item::Run(c) = item {
                if c.state == "running" && !c.background && !is_background(&c.kind) {
                    c.state = if failed { "failed" } else { "done" }.to_string();
                }
            }
        }
    }

    /// alt+r: the next running cluster or workflow card is the selected one. After the last one, none.
    pub(super) fn select_next_run(&mut self) {
        let ids: Vec<String> = self.running_cards().iter().filter(|c| is_stoppable(&c.kind)).map(|c| c.id.clone()).collect();
        if ids.is_empty() {
            self.run_sel = None;
            self.toast("no cluster or workflow runs".to_string());
            return;
        }
        let next = match self.run_sel.as_ref().and_then(|s| ids.iter().position(|i| i == s)) {
            None => Some(0),
            Some(i) if i + 1 < ids.len() => Some(i + 1),
            Some(_) => None,
        };
        self.run_sel = next.map(|i| ids[i].clone());
        match &self.run_sel {
            Some(id) => self.toast(format!("selected {} · alt+x stops it, alt+r takes the next", id)),
            None => self.toast("no card selected".to_string()),
        }
    }

    /// Stops a cluster or a workflow: the card with this id (or the start of it), else the selected card, else the
    /// only one that runs. The existing kill and stop functions do the work.
    pub(super) fn stop_run(&mut self, id: &str) {
        let id = id.trim();
        let mut pool: Vec<RunCard> = Vec::new();
        for c in self.items.iter().filter_map(|i| if let Item::Run(c) = i { Some(c) } else { None }).chain(self.side.run_rows.iter()) {
            if !pool.iter().any(|p| p.id == c.id) {
                pool.push(c.clone());
            }
        }
        let target = if !id.is_empty() {
            pool.iter().find(|c| c.id == id).or_else(|| {
                let hits: Vec<&RunCard> = pool.iter().filter(|c| c.id.starts_with(id)).collect();
                if hits.len() == 1 { Some(hits[0]) } else { None }
            }).cloned()
        } else if let Some(sel) = &self.run_sel {
            pool.iter().find(|c| &c.id == sel).cloned()
        } else {
            let live: Vec<&RunCard> = self.running_cards().into_iter().filter(|c| is_stoppable(&c.kind)).collect();
            if live.len() == 1 { Some(live[0].clone()) } else { None }
        };
        let Some(card) = target else {
            if id.is_empty() {
                self.toast("/stop ID, or alt+r selects a running card and alt+x stops it".to_string());
            } else {
                self.toast(format!("no run {}. /cluster status or /workflow list shows them", id));
            }
            return;
        };
        match card.kind.as_str() {
            "cluster" => {
                let report = penelope_core::clusters::kill(&self.ctx, &card.id);
                self.note("■", "cluster", report, art::ASH);
            }
            "workflow" => match crate::workflows::stop(&self.ctx, &card.id) {
                Ok(text) => self.note("■", "workflow", text, art::ASH),
                Err(e) => self.toast(e),
            },
            "factory" => self.toast(format!("/factory stop {} stops its timer; the run in progress ends by itself", card.id)),
            _ => self.toast("esc stops the turn and its helpers".to_string()),
        }
        self.poll_runs_now();
        self.refresh_side();
    }
}
