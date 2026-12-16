//! The language of the texts Penelope writes for the person: English, German and Spanish. The config key `language`
//! (`en`, `de`, `es`, or `auto`) decides; with `auto` or no key the first of `LC_ALL`, `LC_MESSAGES` and `LANG` that is
//! set decides (`de_DE.UTF-8` is German, `C` and unknown languages are English). Model prompts, tool names and
//! machine-read output stay English. Only text that a person reads in a terminal or in `chat.md` is translated.

use serde_json::Value;
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    De,
    Es,
}

impl Lang {
    /// `de`, `de_DE.UTF-8`, `DE`, `es-MX`. None for `auto`, an empty text and a language that has no table.
    pub fn parse(text: &str) -> Option<Lang> {
        let t = text.trim().to_ascii_lowercase();
        let code: String = t.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
        match code.as_str() {
            "en" => Some(Lang::En),
            "de" => Some(Lang::De),
            "es" => Some(Lang::Es),
            _ => None,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::De => "de",
            Lang::Es => "es",
        }
    }
}

/// The language the locale variables name: the first non-empty value of `lc_all`, `lc_messages` and `lang` decides,
/// as in POSIX. English when it names no table (`C`, `POSIX`, `fr_FR`).
pub fn from_locale(lc_all: Option<&str>, lc_messages: Option<&str>, lang: Option<&str>) -> Lang {
    [lc_all, lc_messages, lang].into_iter().flatten().map(str::trim).find(|v| !v.is_empty())
        .and_then(Lang::parse).unwrap_or(Lang::En)
}

/// The language of the environment. A test run ignores the environment (English), so a machine with `LANG=de_DE` runs
/// the same tests as one with `LANG=C`; `from_locale` is tested with explicit values.
pub fn detect_env() -> Lang {
    if cfg!(test) {
        return Lang::En;
    }
    let get = |k: &str| std::env::var(k).ok();
    from_locale(get("LC_ALL").as_deref(), get("LC_MESSAGES").as_deref(), get("LANG").as_deref())
}

/// The language of a config: the key `language`, else the system locale.
pub fn of(cfg: &Value) -> Lang {
    cfg["language"].as_str().and_then(Lang::parse).unwrap_or_else(detect_env)
}

// 0 = not set by a config yet, 1 to 3 = en, de, es
static CURRENT: AtomicU8 = AtomicU8::new(0);

/// Remembers the language of a loaded config for the code that holds no config (a quota notice that a status line
/// shows). `config::load` calls it.
pub fn configure(cfg: &Value) {
    CURRENT.store(match of(cfg) { Lang::En => 1, Lang::De => 2, Lang::Es => 3 }, Ordering::SeqCst);
}

#[cfg(test)]
thread_local! {
    static TEST_LANG: std::cell::Cell<Option<Lang>> = const { std::cell::Cell::new(None) };
}

/// Sets the language `current()` returns on this thread, or English again with `None`.
#[cfg(test)]
pub fn set_test_lang(lang: Option<Lang>) {
    TEST_LANG.with(|t| t.set(lang));
}

pub fn current() -> Lang {
    #[cfg(test)]
    {
        TEST_LANG.with(|t| t.get()).unwrap_or(Lang::En)
    }
    #[cfg(not(test))]
    match CURRENT.load(Ordering::SeqCst) {
        2 => Lang::De,
        3 => Lang::Es,
        1 => Lang::En,
        _ => detect_env(),
    }
}

/// Picks the text of a language: `pick(lang, "english", "deutsch", "español")`.
pub fn pick<T>(lang: Lang, en: T, de: T, es: T) -> T {
    match lang {
        Lang::En => en,
        Lang::De => de,
        Lang::Es => es,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_locale_name_picks_the_language() {
        assert_eq!(from_locale(None, None, Some("de_DE.UTF-8")), Lang::De);
        assert_eq!(from_locale(None, None, Some("es_MX.UTF-8")), Lang::Es);
        assert_eq!(from_locale(None, None, Some("en_US.UTF-8")), Lang::En);
        assert_eq!(from_locale(None, None, Some("C")), Lang::En);
        assert_eq!(from_locale(None, None, Some("fr_FR.UTF-8")), Lang::En, "a language without a table is English");
        assert_eq!(from_locale(None, None, None), Lang::En);
    }

    #[test]
    fn lc_all_beats_lc_messages_beats_lang_and_an_empty_value_is_skipped() {
        assert_eq!(from_locale(Some("es_ES"), Some("de_DE"), Some("en_US")), Lang::Es);
        assert_eq!(from_locale(Some(""), Some("de_DE"), Some("es_ES")), Lang::De);
        assert_eq!(from_locale(None, None, Some("de")), Lang::De);
        assert_eq!(from_locale(Some("C"), None, Some("de_DE")), Lang::En, "LC_ALL=C wins over LANG, as in POSIX");
    }

    #[test]
    fn the_config_key_beats_the_locale() {
        assert_eq!(of(&json!({"language": "es"})), Lang::Es);
        assert_eq!(of(&json!({"language": "DE"})), Lang::De);
        assert_eq!(of(&json!({"language": "de_AT.UTF-8"})), Lang::De);
        assert_eq!(of(&json!({"language": "auto"})), detect_env());
        assert_eq!(of(&json!({})), detect_env());
        assert_eq!(Lang::parse("klingon"), None);
        assert_eq!(pick(Lang::De, 1, 2, 3), 2);
    }
}
