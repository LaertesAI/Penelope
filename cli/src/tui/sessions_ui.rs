//! The session list of the terminal interface: pinned and archived marks, rename, archive, pin, fork and delete with a
//! confirmation. Also `/rename` and `/edit`.

use super::view::{dialog, fill, on, put};
use super::art::{ASH, CLAY, DIM, INK, PAPER, RAISED};
use super::text::{clip, width};
use super::{App, Item, Overlay};
use penelope_core::backend::Chat;
use penelope_core::sessions;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::Frame;
use serde_json::Value;
use std::rc::Rc;

/// What the list waits for besides a movement.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    None,
    /// The new title, typed inline.
    Rename(String),
    /// A yes for the deletion of the session with this id.
    Delete(String),
}

/// The rows of the list as the last read left them, with the length and time of `sessions.json` they came from.
#[derive(Default)]
pub struct RowCache {
    stamp: (u64, u128),
    archived: bool,
    rows: Option<Rc<Vec<Value>>>,
}

impl RowCache {
    /// Forgets the rows: the next `rows` reads the file again. Every key in the list does this first, because a key
    /// can be an action that changed the file within the same clock tick.
    pub fn clear(&mut self) {
        self.rows = None;
    }
}

fn stamp_of(app: &App) -> (u64, u128) {
    std::fs::metadata(app.ctx.root.join("sessions.json")).map(|m| (m.len(), m.modified().ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0))).unwrap_or((0, 0))
}

/// The rows of the list: pinned first, then the newest. Archived ones only when `archived` is set. The drawing loop asks
/// every frame, so the file is read again only when its length or time changed, or after a key of the list.
pub fn rows(app: &App, archived: bool) -> Rc<Vec<Value>> {
    let stamp = stamp_of(app);
    let mut cache = app.sessions_rows.borrow_mut();
    if let Some(rows) = &cache.rows {
        if cache.stamp == stamp && cache.archived == archived {
            return rows.clone();
        }
    }
    let rows = Rc::new(sessions::tree_rows(sessions::list_json(&app.ctx, archived)["sessions"].as_array().map(Vec::as_slice).unwrap_or_default()));
    *cache = RowCache { stamp, archived, rows: Some(rows.clone()) };
    rows
}

/// `rows` after an action: the cache is dropped first, so the rows show the change.
fn fresh(app: &App, archived: bool) -> Rc<Vec<Value>> {
    app.sessions_rows.borrow_mut().clear();
    rows(app, archived)
}

impl App {
    pub(super) fn open_sessions(&mut self) {
        self.refresh_tabs();
        let rows = fresh(self, false);
        let at = self.session_id.as_ref().and_then(|id| rows.iter().position(|r| r["id"].as_str() == Some(id.as_str()))).unwrap_or(0);
        self.overlay = Overlay::Sessions { sel: at, archived: false, ask: Ask::None };
    }

    /// Deletes a stored session. When it is the open one, the transcript and the counters start again.
    pub(super) fn forget_session(&mut self, id: &str) {
        self.sessions_rows.borrow_mut().clear();
        if sessions::delete(&self.ctx, id) {
            if self.session_id.as_deref() == Some(id) {
                if self.busy.is_some() {
                    self.stop_turn();
                }
                self.turn_gen = self.turn_gen.wrapping_add(1);
                self.busy = None;
                self.streaming = false;
                self.thinking.clear();
                self.items.clear();
                let mut fresh = super::person_chat();
                fresh.mode = self.mode.clone();
                self.chat = Some(fresh);
                self.session_id = None;
                self.tokens = (0, 0);
                self.cached = (0, 0);
                self.turns = 0;
                self.tool_calls = 0;
                self.trail.clear();
                self.learned.clear();
                self.scroll = 0;
            }
            self.refresh_tabs();
            self.refresh_side();
            self.toast(format!("session {} deleted", id));
        } else {
            self.toast("the session was already gone".to_string());
        }
    }

    pub(super) fn sessions_key(&mut self, key: KeyEvent) {
        let Overlay::Sessions { sel, archived, ask } = &self.overlay else { return };
        let (sel, archived, ask) = (*sel, *archived, ask.clone());
        self.sessions_rows.borrow_mut().clear();
        let list = rows(self, archived);
        let row = list.get(sel).cloned();
        let id = row.as_ref().and_then(|r| r["id"].as_str()).unwrap_or("").to_string();
        let set = |app: &mut App, sel: usize, archived: bool, ask: Ask| app.overlay = Overlay::Sessions { sel, archived, ask };
        match ask {
            Ask::Rename(mut text) => match key.code {
                KeyCode::Esc => set(self, sel, archived, Ask::None),
                KeyCode::Enter => {
                    match sessions::rename(&self.ctx, &id, &text) {
                        Ok(()) => self.toast("renamed".to_string()),
                        Err(e) => self.toast(e),
                    }
                    self.refresh_tabs();
                    self.refresh_side();
                    set(self, sel, archived, Ask::None);
                }
                KeyCode::Backspace => {
                    text.pop();
                    set(self, sel, archived, Ask::Rename(text));
                }
                KeyCode::Char(c) if !key.modifiers.contains(ratatui::crossterm::event::KeyModifiers::CONTROL) && !key.modifiers.contains(ratatui::crossterm::event::KeyModifiers::ALT) => {
                    text.push(c);
                    set(self, sel, archived, Ask::Rename(text));
                }
                _ => {}
            },
            Ask::Delete(target) => {
                if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                    self.forget_session(&target);
                    let left = fresh(self, archived).len();
                    set(self, sel.min(left.saturating_sub(1)), archived, Ask::None);
                } else {
                    set(self, sel, archived, Ask::None);
                }
            }
            Ask::None => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => self.overlay = Overlay::None,
                KeyCode::Up => set(self, sel.saturating_sub(1), archived, Ask::None),
                KeyCode::Down => set(self, (sel + 1).min(list.len().saturating_sub(1)), archived, Ask::None),
                KeyCode::Enter => {
                    if let Some(entry) = sessions::all(&self.ctx).into_iter().find(|e| e["id"].as_str() == Some(id.as_str())) {
                        self.overlay = Overlay::None;
                        if self.session_id.as_deref() != Some(id.as_str()) {
                            self.open_session(&entry);
                        }
                    }
                }
                _ if id.is_empty() && !matches!(key.code, KeyCode::Char('h')) => {}
                KeyCode::Char('r') => {
                    let title = row.as_ref().and_then(|r| r["title"].as_str()).unwrap_or("").to_string();
                    set(self, sel, archived, Ask::Rename(title));
                }
                KeyCode::Char('a') => {
                    let on = !row.as_ref().map(|r| r["archived"] == Value::Bool(true)).unwrap_or(false);
                    match sessions::archive(&self.ctx, &id, on) {
                        Ok(()) => self.toast(if on { "archived" } else { "back in the list" }.to_string()),
                        Err(e) => self.toast(e),
                    }
                    self.refresh_tabs();
                    let left = fresh(self, archived).len();
                    set(self, sel.min(left.saturating_sub(1)), archived, Ask::None);
                }
                KeyCode::Char('p') => {
                    let on = !row.as_ref().map(|r| r["pinned"] == Value::Bool(true)).unwrap_or(false);
                    match sessions::pin(&self.ctx, &id, on) {
                        Ok(()) => self.toast(if on { "pinned" } else { "unpinned" }.to_string()),
                        Err(e) => self.toast(e),
                    }
                    let at = fresh(self, archived).iter().position(|r| r["id"].as_str() == Some(id.as_str())).unwrap_or(sel);
                    set(self, at, archived, Ask::None);
                }
                KeyCode::Char('f') => match sessions::fork(&self.ctx, &id) {
                    Ok(new) => {
                        self.refresh_tabs();
                        let at = fresh(self, archived).iter().position(|r| r["id"].as_str() == Some(new.as_str())).unwrap_or(sel);
                        set(self, at, archived, Ask::None);
                        self.toast(format!("forked as {}", new));
                    }
                    Err(e) => self.toast(e),
                },
                KeyCode::Delete | KeyCode::Char('d') => set(self, sel, archived, Ask::Delete(id)),
                KeyCode::Char('h') => set(self, 0, !archived, Ask::None),
                _ => {}
            },
        }
    }

    /// `/rename TITLE`: renames the open session.
    pub(super) fn rename_command(&mut self, title: &str) {
        let Some(id) = self.session_id.clone() else {
            self.toast("this session is stored after its first answer; rename it then".to_string());
            return;
        };
        self.sessions_rows.borrow_mut().clear();
        match sessions::rename(&self.ctx, &id, title) {
            Ok(()) => {
                self.refresh_tabs();
                self.refresh_side();
                self.toast(format!("renamed to {}", clip(title.trim(), 60)));
            }
            Err(e) => self.toast(e),
        }
    }

    /// `/edit`: the last message of the person goes back into the input. The next send replaces it.
    pub(super) fn edit_command(&mut self) {
        if self.busy.is_some() {
            self.toast("a turn is running. esc stops it first".to_string());
            return;
        }
        let Some(text) = self.items.iter().rev().find_map(|i| if let Item::User(t) = i { Some(t.clone()) } else { None }) else {
            self.toast("no request of yours to edit yet".to_string());
            return;
        };
        if self.session_id.is_none() {
            self.toast("this session is stored after its first answer; /edit works then".to_string());
            return;
        }
        self.set_input(&text);
        self.edit_of = Some(text);
        self.toast("edit the request and press enter: the answer to the old one is replaced".to_string());
    }

    /// Sends the edited request: the core cuts the stored history before the old message, the transcript drops it with
    /// its answer, and the turn runs again with the new text. False when the edit was refused (the text goes back).
    pub(super) fn send_edit(&mut self, text: &str) -> bool {
        let Some(id) = self.session_id.clone() else {
            self.toast("no stored session to edit".to_string());
            return false;
        };
        self.sessions_rows.borrow_mut().clear();
        if let Err(e) = sessions::edit_last_user(&self.ctx, &id, text) {
            self.toast(e);
            return false;
        }
        if let Some(at) = self.items.iter().rposition(|i| matches!(i, Item::User(_))) {
            self.items.truncate(at);
        }
        if let Some(entry) = sessions::all(&self.ctx).into_iter().find(|e| e["id"].as_str() == Some(id.as_str())) {
            let chat = Chat::resume(&self.ctx, &entry);
            self.tokens = (chat.input_tokens, chat.output_tokens);
            self.cached = (chat.cached().unwrap_or(0), chat.cached().unwrap_or(0));
            self.turns = chat.turns;
            self.chat = Some(chat);
        }
        self.save_session();
        self.refresh_tabs();
        self.start_turn(text.to_string());
        true
    }
}

pub fn draw(f: &mut Frame, area: Rect, app: &App, sel: usize, archived: bool, ask: &Ask) {
    let list = rows(app, archived);
    let inner = dialog(f, area, if archived { "Sessions · with archived" } else { "Sessions" }, 100, list.len().min(16) as u16 + 7);
    let hint = match ask {
        Ask::Delete(_) => "delete this session for good? y deletes · any other key cancels".to_string(),
        Ask::Rename(_) => "type the new title · enter saves · esc cancels".to_string(),
        Ask::None => "enter opens · r rename · a archive · p pin · f fork · d delete · h archived · ★ pinned".to_string(),
    };
    put(f, inner, inner.x, inner.y, &hint, on(if matches!(ask, Ask::None) { ASH } else { CLAY }, RAISED));
    let rows_room = inner.height.saturating_sub(2) as usize;
    let first = (sel + 1).saturating_sub(rows_room);
    for (i, e) in list.iter().skip(first).take(rows_room).enumerate() {
        let y = inner.y + 2 + i as u16;
        let chosen = first + i == sel;
        let open = app.session_id.as_deref() == e["id"].as_str();
        let (bg, main, side) = if chosen { (CLAY, INK, INK) } else { (RAISED, PAPER, ASH) };
        let row = Rect::new(inner.x.saturating_sub(1), y, inner.width + 2, 1);
        fill(f, row, bg);
        let pinned = e["pinned"] == Value::Bool(true);
        let gone = e["archived"] == Value::Bool(true);
        put(f, row, inner.x, y, if pinned { "★" } else { " " }, on(if chosen { INK } else { CLAY }, bg));
        let meta = match e["turns"].as_u64().unwrap_or(0) {
            1 => format!("{}    1 turn ", sessions::stamp_local(e["updated"].as_u64().unwrap_or(0))),
            n => format!("{}  {:>3} turns", sessions::stamp_local(e["updated"].as_u64().unwrap_or(0)), n),
        };
        put(f, row, inner.x + 2, y, &meta, on(side, bg));
        let title_x = inner.x + 4 + width(&meta) as u16;
        let editing = match (chosen, ask) { (true, Ask::Rename(text)) => Some(text.clone()), _ => None };
        let title = match &editing {
            Some(text) => format!("{}▏", text),
            None => {
                let level = e["level"].as_u64().unwrap_or(0) as usize;
                let branch = if level == 0 { String::new() } else { format!("{}└ ", "  ".repeat(level - 1)) };
                format!("{}{}", branch, e["title"].as_str().unwrap_or(""))
            }
        };
        let tail = if gone { "archived" } else if open { "open" } else { "" };
        let room = (inner.right().saturating_sub(title_x) as usize).saturating_sub(width(tail) + 2);
        put(f, row, title_x, y, &clip(&title, room), on(main, bg).add_modifier(if open || editing.is_some() { Modifier::BOLD } else { Modifier::empty() }));
        put(f, row, inner.right().saturating_sub(width(tail) as u16), y, tail, on(if gone && !chosen { DIM } else { side }, bg));
    }
    if list.is_empty() {
        put(f, inner, inner.x, inner.y + 2, if archived { "no session yet." } else { "no session yet. A session is stored after its first answer." }, on(DIM, RAISED));
    }
}
