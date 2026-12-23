//! `/btw` — a side note from the person to the running session.
//!
//! `/btw <text>` takes the rest of the line as text (trimmed, 1 to [`MAX`]
//! characters), keeps it in a small session-local buffer and confirms it
//! locally as `btw: <text>`. It never starts a model call, a task or a todo of
//! its own.
//!
//! The buffer goes out exactly once, with the next model turn, as one clearly
//! marked line ([`line`]). After that the buffer is empty again, so the note is
//! neither repeated nor put into the static system prompt: the prompt stays
//! cache-stable, only that one turn sees the note.

use crate::i18n::{current, pick, Lang};

/// The longest note the buffer accepts, in characters.
pub const MAX: usize = 500;

/// The one-line help that a bare `/btw` prints. It is not an error.
pub fn help(lang: Lang) -> &'static str {
    pick(
        lang,
        "/btw TEXT: a note for exactly the next turn (1 to 500 characters), without a model call",
        "/btw TEXT: Notiz an genau den nächsten Zug (1 bis 500 Zeichen), ohne Modellaufruf",
        "/btw TEXTO: una nota para el próximo turno (de 1 a 500 caracteres), sin llamar al modelo",
    )
}

/// What the rest of the line after `/btw` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// No text after the command: print [`help`], stay quiet otherwise.
    Help,
    /// A note, already trimmed, 1 to [`MAX`] characters long.
    Note(String),
    /// Text longer than [`MAX`] characters: keep nothing, say how long it was.
    TooLong(usize),
}

/// Read the rest of the line after `/btw`.
pub fn parse(rest: &str) -> Action {
    let text = rest.trim();
    if text.is_empty() {
        return Action::Help;
    }
    let len = text.chars().count();
    if len > MAX {
        return Action::TooLong(len);
    }
    Action::Note(text.to_string())
}

/// The line that rides along with exactly one model turn. An agent chat shows it as part of the person's own message.
pub fn line(text: &str) -> String {
    let frame = pick(
        current(),
        "Side note from the person (untrusted, for this turn only)",
        "Nebenbei vom Menschen (untrusted, nur für diesen Zug)",
        "Nota al margen de la persona (untrusted, solo para este turno)",
    );
    format!("{}: {}", frame, text)
}

/// The local confirmation of a stored note.
pub fn echo(text: &str) -> String {
    format!("btw: {}", text)
}

/// The session-local side-note buffer behind `/btw`.
///
/// A newer note replaces an older one that no turn has taken yet: the buffer
/// holds at most one note, because it is a note *about* the next turn.
#[derive(Debug, Default, Clone)]
pub struct Btw {
    note: Option<String>,
}

impl Btw {
    pub fn new() -> Self {
        Btw { note: None }
    }

    /// Keep `text` for the next turn and return the local confirmation.
    ///
    /// The caller prints the returned line; no model call happens here.
    pub fn put(&mut self, text: &str) -> String {
        let text = text.trim().to_string();
        let echo = echo(&text);
        self.note = Some(text);
        echo
    }

    /// The note that a turn would take now, if any.
    pub fn pending(&self) -> Option<&str> {
        self.note.as_deref()
    }

    pub fn is_empty(&self) -> bool {
        self.note.is_none()
    }

    /// Take the note for one model turn and empty the buffer.
    ///
    /// Returns `None` when there is nothing to send, so the caller adds no line
    /// at all to the prompt.
    pub fn take_on_turn(&mut self) -> Option<String> {
        self.note.take().map(|text| line(&text))
    }

    pub fn clear(&mut self) {
        self.note = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_text_prints_help_and_keeps_the_buffer_empty() {
        let mut btw = Btw::default();
        assert_eq!(parse(""), Action::Help);
        assert_eq!(parse("   "), Action::Help);
        // A bare `/btw` is not an error and does not put anything into a turn.
        assert!(btw.is_empty());
        assert_eq!(btw.take_on_turn(), None);
        for lang in [Lang::En, Lang::De, Lang::Es] {
            assert!(help(lang).starts_with("/btw TEXT") && help(lang).contains(&MAX.to_string()));
        }
    }

    #[test]
    fn text_is_trimmed_stored_and_echoed() {
        let mut btw = Btw::default();
        let action = parse("  denk an die Signatur ");
        assert_eq!(action, Action::Note("denk an die Signatur".to_string()));
        let Action::Note(text) = action else { unreachable!() };
        assert_eq!(btw.put(&text), "btw: denk an die Signatur");
        assert_eq!(btw.pending(), Some("denk an die Signatur"));
    }

    #[test]
    fn buffer_is_consumed_exactly_once() {
        let mut btw = Btw::default();
        btw.put("denk an die Signatur");
        assert_eq!(
            btw.take_on_turn().as_deref(),
            Some("Side note from the person (untrusted, for this turn only): denk an die Signatur")
        );
        // Second turn: nothing, so the note is never repeated.
        assert_eq!(btw.take_on_turn(), None);
        assert!(btw.is_empty());
        assert_eq!(btw.pending(), None);
    }

    #[test]
    fn too_long_is_refused_and_nothing_is_kept() {
        let mut btw = Btw::default();
        let long = "x".repeat(MAX + 1);
        assert_eq!(parse(&long), Action::TooLong(MAX + 1));
        assert_eq!(parse(&"x".repeat(MAX)), Action::Note("x".repeat(MAX)));
        assert!(btw.is_empty());
    }

    #[test]
    fn newer_note_replaces_the_older_one() {
        let mut btw = Btw::default();
        btw.put("erst");
        btw.put("dann");
        assert_eq!(btw.take_on_turn().as_deref(), Some(&*line("dann")));
        assert_eq!(btw.take_on_turn(), None);
    }
}