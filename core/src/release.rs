//! Penelope runs only with a signed-in Laertes account, and the account server keeps it locked until the first release.
//!
//! The server decides: `/api/desktop/me` answers with `access.state` "open" or "locked". The last answer lives under
//! `onboarding` in the global `config.json`, which the terminal client and Penelope Desktop share, so an open account
//! also starts without a network and a factory timer runs without a second sign-in.

use crate::cloud::{self, AccessError};
use crate::config::Ctx;
use crate::i18n::{pick, Lang};
use serde_json::Value;

/// Why Penelope does not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    SignIn,
    Locked,
    /// The server gave no answer for an account that is not known to be open.
    Unreachable(String),
}

impl Refusal {
    pub fn text(&self, lang: Lang) -> String {
        match self {
            Refusal::SignIn => pick(
                lang,
                "Please sign in with your Laertes account first: penelope login laertes (without a browser: penelope login laertes --device)",
                "Bitte melde dich zuerst mit deinem Laertes-Konto an: penelope login laertes (ohne Browser: penelope login laertes --device)",
                "Primero inicia sesión con tu cuenta de Laertes: penelope login laertes (sin navegador: penelope login laertes --device)",
            )
            .to_string(),
            Refusal::Locked => pick(
                lang,
                "Penelope is locked until the first release. You will get an email from Penelope when it starts.",
                "Penelope ist bis zum ersten Release gesperrt. Zum Start bekommst du eine E-Mail von Penelope.",
                "Penelope está bloqueada hasta la primera versión. Recibirás un correo de Penelope cuando empiece.",
            )
            .to_string(),
            Refusal::Unreachable(why) => format!(
                "{} ({})",
                pick(
                    lang,
                    "The account server did not answer, so your access could not be checked. Please try again with a network connection.",
                    "Der Kontoserver hat nicht geantwortet, dein Zugang ließ sich nicht prüfen. Bitte versuche es mit Internetverbindung erneut.",
                    "El servidor de cuentas no respondió y no se pudo comprobar tu acceso. Inténtalo de nuevo con conexión a internet.",
                ),
                why
            ),
        }
    }
}

/// A test build runs without an account unless the test asks for the gate. No production build has this way around.
fn off_in_tests() -> bool {
    cfg!(any(test, feature = "test-fake")) && std::env::var("PENELOPE_RELEASE_GATE").as_deref() != Ok("1")
}

fn saved() -> Value {
    cloud::user_config().map(|c| c["onboarding"].clone()).unwrap_or(Value::Null)
}

fn is_open(onboarding: &Value) -> bool {
    onboarding["account"].as_str() == Some("connected") && onboarding["access"].as_str() == Some("open")
}

/// The check in front of every command that uses Penelope. It asks the server only while the saved answer is not "open".
pub fn require() -> Result<(), Refusal> {
    if off_in_tests() || cloud::is_hosted_server() || is_open(&saved()) {
        return Ok(());
    }
    ask_server()
}

fn home_ctx() -> Ctx {
    crate::config::load(&crate::platform::penelope_home())
}

fn ask_server() -> Result<(), Refusal> {
    let mut home = home_ctx();
    let root = home.root.clone();
    let site = cloud::site_url(&home, None);
    let tokens = cloud::sign_in_tokens();
    // An old token (a variable of the shell, the file of an ended session) must not hide a newer sign-in.
    for token in &tokens {
        let answer = cloud::account_access(&site, token);
        if cloud::sign_in_tokens() != tokens {
            return Err(Refusal::SignIn); // somebody signed out or in meanwhile: this answer belongs to the account before
        }
        match answer {
            Ok((account, open)) => {
                let access = if open { "open" } else { "locked" };
                // An answer that cannot be saved still counts; the next start asks again.
                let _ = cloud::save_onboarding_at(&root, &mut home, "connected", access, &account.email, &account.plan, &site);
                return if open { Ok(()) } else { Err(Refusal::Locked) };
            }
            Err(AccessError::SignedOut) => continue,
            Err(AccessError::Failed(why)) => return Err(Refusal::Unreachable(why)),
        }
    }
    if !tokens.is_empty() {
        forget();
    }
    Err(Refusal::SignIn)
}

/// Asks again behind an interactive start, so a session that ended on the website ends here with the next start. Only for
/// a sign-in of the terminal client: Penelope Desktop checks its own.
pub fn refresh_in_background() {
    if off_in_tests() || saved()["by"].as_str() != Some("cli") {
        return;
    }
    std::thread::spawn(|| {
        let _ = ask_server();
    });
}

/// The token is gone or the server ended it: the saved sign-in goes with it, if it is one of the terminal client. A
/// sign-in of Penelope Desktop has its own token in the keychain of the system and stays.
pub fn forget() {
    let now = saved();
    if now["by"].as_str() == Some("cli") {
        let mut home = home_ctx();
        let root = home.root.clone();
        let _ = cloud::save_onboarding_at(&root, &mut home, "", "", "", "", now["site"].as_str().unwrap_or(""));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_connected_and_open_account_counts_as_open() {
        assert!(is_open(&json!({"account": "connected", "access": "open"})));
        for (account, access) in [("connected", "locked"), ("connected", ""), ("connected", "OPEN"), ("skipped", "open"), ("", "open"), ("none", "open")] {
            assert!(!is_open(&json!({"account": account, "access": access})), "{account:?} {access:?}");
        }
        assert!(!is_open(&Value::Null), "a fresh install is not signed in");
    }

    #[test]
    fn every_refusal_says_what_to_do_in_each_language() {
        for lang in [Lang::En, Lang::De, Lang::Es] {
            assert!(Refusal::SignIn.text(lang).contains("penelope login laertes --device"));
            assert!(!Refusal::Locked.text(lang).is_empty());
            assert!(Refusal::Unreachable("dns".into()).text(lang).ends_with("(dns)"));
        }
        assert!(Refusal::Locked.text(Lang::De).contains("bis zum ersten Release gesperrt"));
    }
}
