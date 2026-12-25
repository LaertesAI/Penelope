//! The inbox in the terminal interface: a counter in the footer, a toast for a new event, the list on `/inbox`,
//! `/msg TO TEXT`, and the note for the messages another session left for this one.

use super::view::{dialog, fill, on, put};
use super::art::{ASH, CLAY, DIM, INK, PAPER, RAISED, SEA};
use super::text::{clean, clip, width};
use super::{App, Overlay};
use penelope_core::inbox;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::Frame;
use serde_json::Value;
use std::time::{Duration, Instant};

/// How often the inbox files are looked at.
pub const POLL: Duration = Duration::from_secs(5);

/// The icon of an event kind.
pub fn icon(kind: &str) -> &'static str {
    match kind {
        "factory_done" => "⚙",
        "factory_failed" | "factory_refused" => "⚠",
        "cluster_done" => "❖",
        "workflow_done" => "≋",
        "memory_updated" => "◆",
        "skill_learned" => "✦",
        "question_waiting" => "?",
        "message" => "✉",
        "factory_suggestion" | "build_suggestion" => "◇",
        _ => "·",
    }
}

fn str_of<'a>(e: &'a Value, key: &str) -> &'a str {
    e[key].as_str().unwrap_or("")
}

/// A field of an event as one drawable line: no terminal control, whitespace as single spaces.
fn line_of(e: &Value, key: &str) -> String {
    clean(str_of(e, key)).split_whitespace().collect::<Vec<_>>().join(" ")
}

impl App {
    /// The events as the list shows them: the newest first.
    pub(super) fn inbox_load(&mut self) {
        self.inbox_rows = inbox::list(&self.ctx, false, None, 50);
        self.inbox_unread = inbox::unread_count(&self.ctx, None);
    }

    /// Remembers the unread events that are there at the start, so only later ones raise a toast.
    pub(super) fn inbox_seed(&mut self) {
        let unread = inbox::list(&self.ctx, true, None, usize::MAX);
        self.inbox_unread = unread.len();
        self.inbox_seen = unread.iter().filter_map(|e| e["id"].as_str().map(str::to_string)).collect();
        self.inbox_stamp = self.inbox_files();
    }

    /// Size and time of the two inbox files. An unchanged pair means nothing new, so the poll reads nothing.
    fn inbox_files(&self) -> Vec<(u64, std::time::SystemTime)> {
        ["inbox.jsonl", "inbox-read.json"].iter().map(|name| std::fs::metadata(self.ctx.root.join(name))
            .map(|m| (m.len(), m.modified().unwrap_or(std::time::UNIX_EPOCH))).unwrap_or((0, std::time::UNIX_EPOCH))).collect()
    }

    /// The poll of the drawing loop: every 5 seconds a look at two files, and a read only when one changed.
    pub(super) fn poll_inbox(&mut self) {
        if self.inbox_poll.elapsed() >= POLL {
            self.poll_inbox_now();
        }
    }

    /// Counts the unread events and shows the new ones: a toast, and for the memory a dim line in the transcript.
    pub(super) fn poll_inbox_now(&mut self) {
        self.inbox_poll = Instant::now();
        let stamp = self.inbox_files();
        if stamp == self.inbox_stamp {
            return;
        }
        self.inbox_stamp = stamp;
        let unread = inbox::list(&self.ctx, true, None, usize::MAX);
        self.inbox_unread = unread.len();
        let mut fresh: Vec<Value> = Vec::new();
        for e in unread.iter().rev() {                                    // oldest first
            if let Some(id) = e["id"].as_str() {
                if self.inbox_seen.insert(id.to_string()) {
                    fresh.push(e.clone());
                }
            }
        }
        self.inbox_seen.retain(|id| unread.iter().any(|e| e["id"].as_str() == Some(id.as_str())) || fresh.iter().any(|e| e["id"].as_str() == Some(id.as_str())));
        if matches!(self.overlay, Overlay::Inbox { .. }) {
            self.inbox_rows = inbox::list(&self.ctx, false, None, 50);
        }
        for e in &fresh {
            if str_of(e, "kind") == "memory_updated" {
                let text = if str_of(e, "text").is_empty() { line_of(e, "title") } else { line_of(e, "text") };
                self.note("◆", "memory", format!("Knowledge tree updated: {}", text), DIM);
            }
        }
        match fresh.len() {
            0 => {}
            1 => self.toast(format!("{} {} · /inbox", icon(str_of(&fresh[0], "kind")), clip(&line_of(&fresh[0], "title"), 70))),
            n => self.toast(format!("✉ {} new events · /inbox", n)),
        }
    }

    pub(super) fn open_inbox(&mut self) {
        self.inbox_load();
        self.overlay = Overlay::Inbox { sel: 0, armed: false };
    }

    /// `/msg TO TEXT`: leaves a message for another session. TO is an id, a title or `all`.
    pub(super) fn msg_command(&mut self, rest: &str) {
        let (to, text) = rest.split_once(char::is_whitespace).map(|(a, b)| (a.trim(), b.trim())).unwrap_or((rest.trim(), ""));
        if to.is_empty() || text.is_empty() {
            self.toast("/msg TO TEXT with TO a session id, a title or all. /inbox shows the replies".to_string());
            return;
        }
        let from = self.session_id.clone().unwrap_or_else(|| "user".to_string());
        match inbox::send_message(&self.ctx, to, text, &from) {
            Ok(done) => self.toast(format!("{} · the reply shows in /inbox", done)),
            Err(e) => self.toast(e),
        }
        self.poll_inbox_now();
    }

    /// Before a turn: the messages this session has not received show as one note each. The core hands the same
    /// messages to the model with the turn and records them as received when the turn succeeded.
    pub(super) fn note_messages(&mut self) {
        let Some(id) = self.session_id.clone() else { return };
        for e in inbox::pending_events(&self.ctx, &id) {
            self.note("✉", "message", format!("from {}: {}", line_of(&e, "from"), line_of(&e, "text")), SEA);
        }
    }

    /// What Enter shows for one event: the cluster, the factories, the workflow journal, the waypoint, the skills.
    fn inbox_target(&self, e: &Value) -> (String, String) {
        let (kind, r) = (str_of(e, "kind"), str_of(e, "ref"));
        let plain = || {
            let mut body = format!("{}\n{}\n\n{}", penelope_core::sessions::stamp_local(e["at"].as_u64().unwrap_or(0)), clean(str_of(e, "from")), clean(str_of(e, "text")));
            if !str_of(e, "session").is_empty() {
                body.push_str(&format!("\n\nfor session {}", clean(str_of(e, "session"))));
            }
            (clean(str_of(e, "title")), body)
        };
        match kind {
            "factory_done" | "factory_failed" | "factory_refused" => ("Factories".to_string(), penelope_core::factories::list_text(&self.ctx)),
            "cluster_done" if !r.is_empty() => ("Cluster".to_string(), penelope_core::clusters::status_text(&self.ctx, Some(r))),
            "workflow_done" if !r.is_empty() => match crate::workflows::status(&self.ctx, r) {
                Ok(text) => (format!("Workflow {}", r), text),
                Err(_) => plain(),
            },
            "memory_updated" if !r.is_empty() => ("Memory map: the way".to_string(), penelope_core::tools::memory_go(&self.ctx, r)),
            "memory_updated" => ("Memory map".to_string(), penelope_core::tools::memory_map(&self.ctx)),
            "skill_learned" => {
                let list = penelope_core::skills::list(&self.ctx);
                let mine: Vec<String> = list.iter().filter(|(n, _)| n == r).map(|(n, d)| format!("{}: {}", n, d)).collect();
                if mine.is_empty() { plain() } else { ("Skill".to_string(), mine.join("\n")) }
            }
            _ => plain(),
        }
    }

    /// The session an event belongs to or came from, when it is stored: it is what `o` opens.
    fn inbox_session(&self, e: &Value) -> Option<Value> {
        let all = penelope_core::sessions::all(&self.ctx);
        [str_of(e, "session"), str_of(e, "from")].iter().filter(|id| !id.is_empty())
            .find_map(|id| all.iter().find(|s| s["id"].as_str() == Some(id)).cloned())
    }

    pub(super) fn inbox_key(&mut self, key: KeyEvent) {
        let Overlay::Inbox { sel, armed } = &mut self.overlay else { return };
        let was_armed = *armed;
        *armed = false;
        let last = self.inbox_rows.len().saturating_sub(1);
        let row = self.inbox_rows.get(*sel).cloned();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.overlay = Overlay::None,
            KeyCode::Up => *sel = sel.saturating_sub(1),
            KeyCode::Down => *sel = (*sel + 1).min(last),
            KeyCode::PageUp => *sel = sel.saturating_sub(8),
            KeyCode::PageDown => *sel = (*sel + 8).min(last),
            KeyCode::Enter => {
                if let Some(e) = row {
                    if let Some(id) = e["id"].as_str() {
                        inbox::mark_read(&self.ctx, &[id.to_string()]);
                    }
                    let (title, body) = self.inbox_target(&e);
                    self.inbox_load();
                    self.pager(&title, body);
                }
            }
            KeyCode::Char('o') => {
                if let Some(entry) = row.as_ref().and_then(|e| self.inbox_session(e)) {
                    if let Some(id) = row.as_ref().and_then(|e| e["id"].as_str()) {
                        inbox::mark_read(&self.ctx, &[id.to_string()]);
                    }
                    self.overlay = Overlay::None;
                    self.open_session(&entry);
                    self.inbox_load();
                } else {
                    self.toast("this event names no stored session".to_string());
                }
            }
            KeyCode::Char('r') => {
                if let Some(id) = row.as_ref().and_then(|e| e["id"].as_str()) {
                    inbox::mark_read(&self.ctx, &[id.to_string()]);
                }
                self.inbox_load();
            }
            KeyCode::Char('R') => {
                let n = inbox::mark_all_read(&self.ctx, None);
                self.inbox_load();
                self.toast(format!("{} marked read", n));
            }
            KeyCode::Char('c') => {
                if was_armed {
                    let n = inbox::clear(&self.ctx);
                    self.inbox_load();
                    self.inbox_seen.clear();
                    self.toast(format!("{} events deleted", n));
                } else {
                    if let Overlay::Inbox { armed, .. } = &mut self.overlay { *armed = true; }
                    self.toast("press c again to delete every event".to_string());
                }
            }
            _ => {}
        }
        self.poll_inbox_stamp();
        if let Overlay::Inbox { sel, .. } = &mut self.overlay {
            *sel = (*sel).min(self.inbox_rows.len().saturating_sub(1));
        }
    }

    /// An action of this interface changed the files itself; the next poll must not count it as news.
    fn poll_inbox_stamp(&mut self) {
        self.inbox_stamp = self.inbox_files();
    }
}

pub fn draw(f: &mut Frame, area: Rect, app: &App, sel: usize, armed: bool) {
    let rows = &app.inbox_rows;
    let inner = dialog(f, area, &format!("Inbox · {} unread", app.inbox_unread), 110, rows.len().min(18) as u16 + 7);
    let hint = if armed { "c again deletes every event · any other key cancels" } else { "enter opens · o its session · r read · R all read · c clear · newest first" };
    put(f, inner, inner.x, inner.y, hint, on(if armed { CLAY } else { ASH }, RAISED));
    if rows.is_empty() {
        put(f, inner, inner.x, inner.y + 2, "no event yet. Factories, clusters, workflows, the memory and other sessions write here.", on(DIM, RAISED));
        return;
    }
    let room = inner.height.saturating_sub(2) as usize;
    let first = (sel + 1).saturating_sub(room);
    for (i, e) in rows.iter().skip(first).take(room).enumerate() {
        let y = inner.y + 2 + i as u16;
        let chosen = first + i == sel;
        let unread = e["read"] != Value::Bool(true);
        let (bg, main, side) = if chosen { (CLAY, INK, INK) } else { (RAISED, PAPER, ASH) };
        let row = Rect::new(inner.x.saturating_sub(1), y, inner.width + 2, 1);
        fill(f, row, bg);
        let when = penelope_core::sessions::stamp_local(e["at"].as_u64().unwrap_or(0));
        let head = format!("{} {} ", if unread { "●" } else { "○" }, icon(str_of(e, "kind")));
        put(f, row, inner.x, y, &head, on(side, bg));
        let title = clip(&line_of(e, "title"), 34);
        let mut x = inner.x + width(&head) as u16;
        let weight = if unread { Modifier::BOLD } else { Modifier::empty() };
        put(f, row, x, y, &title, on(main, bg).add_modifier(weight));
        x += width(&title) as u16 + 2;
        let text = line_of(e, "text");
        let space = (inner.right().saturating_sub(x) as usize).saturating_sub(width(&when) + 2);
        put(f, row, x, y, &clip(&text, space), on(side, bg));
        put(f, row, inner.right().saturating_sub(width(&when) as u16), y, &when, on(side, bg));
    }
}
