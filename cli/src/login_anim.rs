//! Interactive Codex-style terminal login flow and step animations for Laertes accounts.
//!
//! Runs OAuth 2.0 PKCE S256 via browser loopback (`penelope_core::cloud::login_oauth`) or RFC 8628 device-code sign-in
//! for headless/SSH terminals. `require_account` stands in front of every command that uses Penelope.

use penelope_core::cloud::{self, AccountSession, LoginStep};
use penelope_core::config::Ctx;
use penelope_core::i18n::{self, pick, Lang};
use penelope_core::release::{self, Refusal};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyModifiers};
use ratatui::crossterm::terminal;
use std::io::{BufRead, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const ORB_FRAMES: &[&str] = &["◐", "◓", "◑", "◒"];
const INTRO_GLYPHS: &[&str] = &["·", "∘", "○", "◎", "◈"];

struct RawTerm;

impl RawTerm {
    fn enter() -> Option<Self> {
        terminal::enable_raw_mode().ok()?;
        let _ = write!(std::io::stdout(), "\x1b[?25l");
        let _ = std::io::stdout().flush();
        Some(Self)
    }
}

impl Drop for RawTerm {
    fn drop(&mut self) {
        let _ = write!(std::io::stdout(), "\x1b[?25h");
        let _ = std::io::stdout().flush();
        let _ = terminal::disable_raw_mode();
    }
}

fn color_enabled() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if let Ok(v) = std::env::var("PENELOPE_COLOR") {
        let low = v.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "0" | "false" | "off" | "no" | "never") {
            return false;
        }
    }
    std::io::stdout().is_terminal()
}

fn reduced_motion(ctx: &Ctx) -> bool {
    ctx.cfg["tui"]["reduced_motion"].as_bool() == Some(true)
        || std::env::var("PENELOPE_REDUCED_MOTION")
            .ok()
            .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
            .unwrap_or(false)
}

/// Rings the terminal bell when stdout is a TTY and `sound` / `tui.sound` is enabled.
pub fn ring_bell_if_enabled(ctx: &Ctx) {
    let sound_on = ctx.cfg["sound"]
        .as_bool()
        .or_else(|| ctx.cfg["tui"]["sound"].as_bool())
        .unwrap_or(true);
    if !cfg!(test) && sound_on && std::io::stdout().is_terminal() {
        let _ = std::io::stdout().write_all(b"\x07");
        let _ = std::io::stdout().flush();
    }
}

fn term_cols() -> usize {
    terminal::size().map(|(w, _)| w as usize).unwrap_or(80).clamp(40, 120)
}

fn clip_plain(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars || max_chars < 4 {
        return text.chars().take(max_chars).collect();
    }
    let head: String = text.chars().take(max_chars - 1).collect();
    format!("{}…", head)
}

fn draw_block(lines: &[String], prev_lines: usize) -> usize {
    let mut out = std::io::stdout();
    if prev_lines > 0 {
        let _ = write!(out, "\x1b[{}A", prev_lines);
    }
    for line in lines {
        let _ = write!(out, "\r{}\x1b[K\r\n", line);
    }
    let _ = out.flush();
    lines.len()
}

fn style(text: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{}m{}\x1b[0m", code, text)
    } else {
        text.to_string()
    }
}

fn render_gate_lines(
    site: &str,
    selected: usize,
    glyph: &str,
    error: Option<&str>,
    color: bool,
    cols: usize,
    lang: Lang,
) -> Vec<String> {
    let w = cols.min(72);
    let inner = w.saturating_sub(2);
    let title = format!(" {} Penelope · {} ", glyph, pick(lang, "Laertes account", "Laertes Konto", "Cuenta de Laertes"));
    let top = format!(
        "╭─{}{}",
        style(&title, "1;38;2;217;158;96", color),
        "─".repeat(inner.saturating_sub(title.chars().count() + 1)) + "╮"
    );
    let bottom = format!("╰{}╯", "─".repeat(inner));
    let mut lines = Vec::new();
    lines.push(top);
    lines.push(format!(
        "  {} {}",
        style(pick(lang, "Server:", "Server:", "Servidor:"), "2", color),
        style(&clip_plain(site, inner.saturating_sub(11)), "36", color)
    ));
    let options = [
        (
            "1",
            pick(lang, "Sign in with Laertes account", "Mit Laertes-Konto anmelden", "Entrar con tu cuenta de Laertes"),
            pick(lang, "Browser OAuth PKCE · recommended", "Browser-OAuth PKCE · empfohlen", "OAuth PKCE · recomendado"),
        ),
        (
            "2",
            pick(lang, "Sign in with one-time code", "Mit Einmalcode anmelden", "Entrar con código de un solo uso"),
            pick(lang, "device code for SSH / headless", "Gerätecode für SSH / Headless", "para SSH / sin pantalla"),
        ),
    ];
    for (idx, (num, label, hint)) in options.iter().enumerate() {
        let active = idx == selected;
        let ptr = if active { style("›", "1;38;2;217;158;96", color) } else { " ".to_string() };
        let key_tag = style(&format!("[{}]", num), if active { "1;36" } else { "2" }, color);
        let title_styled = style(label, if active { "1;97" } else { "0" }, color);
        let hint_styled = style(&format!(" · {}", hint), "2", color);
        let line = format!("  {} {} {}{}", ptr, key_tag, title_styled, hint_styled);
        lines.push(line);
    }
    if let Some(err) = error {
        lines.push(format!("  {}", style(&clip_plain(&format!("! {}", err), inner.saturating_sub(3)), "1;31", color)));
    } else {
        let keys = pick(
            lang,
            "↑↓ / 1-2 choose · Enter start · u server URL · Esc cancel",
            "↑↓ / 1-2 wählen · Enter starten · u Server-URL · Esc abbrechen",
            "↑↓ / 1-2 elegir · Enter iniciar · u URL del servidor · Esc cancelar",
        );
        lines.push(format!("  {}", style(&clip_plain(keys, inner.saturating_sub(3)), "2", color)));
    }
    lines.push(bottom);
    lines
}

/// The progress block of the browser sign-in. `stage`: 0 callback, 1 browser waiting, 2 exchanging, 3 done.
fn render_oauth_lines(stage: u8, spin: &str, color: bool, cols: usize, lang: Lang) -> Vec<String> {
    let mark = |done_at: u8, active_at: u8| -> String {
        if stage >= done_at {
            style("✓", "1;32", color)
        } else if stage == active_at {
            style(spin, "1;36", color)
        } else {
            style("·", "2", color)
        }
    };
    let title = pick(lang, "Laertes browser sign-in", "Laertes Browser-Anmeldung", "Inicio de sesión de Laertes en el navegador");
    let keys = pick(
        lang,
        "[d] device code instead · [Esc] cancel",
        "[d] Gerätecode stattdessen · [Esc] abbrechen",
        "[d] usar código de dispositivo · [Esc] cancelar",
    );
    vec![
        format!("  {} {}", style("◈", "1;38;2;217;158;96", color), style(title, "1;97", color)),
        format!("  {} {}", mark(1, 0), pick(lang, "Local PKCE callback ready", "Lokaler PKCE-Callback bereit", "Callback PKCE local listo")),
        format!(
            "  {} {}",
            mark(2, 1),
            pick(lang, "Waiting for confirmation in the browser …", "Warte auf Bestätigung im Browser …", "Esperando la confirmación en el navegador …")
        ),
        format!(
            "  {} {}",
            mark(3, 2),
            pick(lang, "Check & store the session token", "Sitzungs-Token prüfen & sichern", "Comprobar y guardar el token de sesión")
        ),
        format!("  {}", style(&clip_plain(keys, cols.saturating_sub(4)), "2", color)),
    ]
}

/// The progress block of the device-code sign-in. An empty `user_code` means the server has not sent one yet.
fn render_device_lines(verify_uri: &str, user_code: &str, spin: &str, color: bool, cols: usize, lang: Lang) -> Vec<String> {
    let title = pick(lang, "Laertes device code sign-in", "Laertes Gerätecode-Anmeldung", "Inicio de sesión de Laertes con código");
    let mut rows = vec![format!("  {} {}", style(spin, "1;38;2;217;158;96", color), style(title, "1;97", color))];
    if user_code.is_empty() {
        rows.push(format!("  {}", pick(lang, "Requesting a code …", "Code wird angefordert …", "Solicitando un código …")));
        rows.push(String::new());
    } else {
        rows.push(format!("  URL:  {}", style(&clip_plain(verify_uri, cols.saturating_sub(10)), "36", color)));
        rows.push(format!("  {} {}", pick(lang, "Code:", "Code:", "Código:"), style(user_code, "1;38;2;217;158;96", color)));
    }
    let keys = pick(
        lang,
        "The confirmation is detected automatically · [Esc] cancel",
        "Bestätigung wird automatisch erkannt · [Esc] abbrechen",
        "La confirmación se detecta sola · [Esc] cancelar",
    );
    rows.push(format!("  {}", style(keys, "2", color)));
    rows
}

/// The line after a successful sign-in: account and plan.
fn connected_line(session: &AccountSession, lang: Lang) -> String {
    let (who, plan) = (session.label(lang), &session.plan);
    pick(
        lang,
        format!("Connected as {} · plan: {}", who, plan),
        format!("Verbunden als {} · Plan: {}", who, plan),
        format!("Conectado como {} · plan: {}", who, plan),
    )
}

fn prompt_site_url(current: &str, lang: Lang) -> Option<String> {
    println!();
    print!("{} [{}]: ", pick(lang, "Laertes server URL", "Laertes Server-URL", "URL del servidor de Laertes"), current);
    let _ = std::io::stdout().flush();
    let mut buf = String::new();
    if std::io::stdin().lock().read_line(&mut buf).is_err() {
        return None;
    }
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        return Some(current.to_string());
    }
    Some(trimmed.to_string())
}

fn celebrate_connected(ctx: &Ctx, session: &AccountSession, color: bool) {
    let reduced = reduced_motion(ctx);
    let frames: &[&str] = if reduced { &["✓"] } else { &["◌", "◎", "✓"] };
    let mut prev = 0usize;
    let cols = term_cols().min(72);
    for g in frames {
        let header = format!(
            "  {} {}",
            style(g, "1;32", color),
            style(
                &clip_plain(&connected_line(session, i18n::of(&ctx.cfg)), cols.saturating_sub(6)),
                "1;97",
                color
            )
        );
        let sub = format!("    {}", style(&clip_plain(&session.site, cols.saturating_sub(6)), "2", color));
        prev = draw_block(&[header, sub], prev);
        if !reduced {
            std::thread::sleep(Duration::from_millis(85));
        }
    }
    ring_bell_if_enabled(ctx);
    if !reduced {
        std::thread::sleep(Duration::from_millis(320));
    }
}

enum OAuthUiEvent {
    Step(LoginStep),
    Done(Result<AccountSession, String>),
}

/// Runs animated OAuth 2.0 PKCE browser login; returns `Err("switch_device")` if user hits `d`.
fn run_oauth_animated(ctx: &mut Ctx, site_override: Option<&str>) -> Result<AccountSession, String> {
    let color = color_enabled();
    let reduced = reduced_motion(ctx);
    let lang = i18n::of(&ctx.cfg);
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<OAuthUiEvent>();
    let mut worker_ctx = ctx.clone();
    let site_owned = site_override.map(str::to_string);
    let worker_cancel = cancel.clone();

    std::thread::spawn(move || {
        let res = cloud::login_oauth(
            &mut worker_ctx,
            site_owned.as_deref(),
            cloud::BROWSER_WAIT,
            Some(worker_cancel.as_ref()),
            |step| {
                let _ = tx.send(OAuthUiEvent::Step(step));
            },
        );
        let _ = tx.send(OAuthUiEvent::Done(res));
    });

    let _raw = RawTerm::enter();
    let mut stage = 0u8; // 0 callback, 1 browser waiting, 2 exchanging, 3 done
    let mut tick = 0usize;
    let mut prev = 0usize;
    let mut printed_url = false;
    let mut switch_device = false;
    let mut final_res: Option<Result<AccountSession, String>> = None;

    loop {
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OAuthUiEvent::Step(LoginStep::PreparingCallback { .. }) => stage = stage.max(1),
                OAuthUiEvent::Step(LoginStep::OpeningBrowser { authorize_url }) => {
                    stage = stage.max(1);
                    if !printed_url {
                        printed_url = true;
                        // Print URL above the redrawing progress block so wrapping never skews line count.
                        if prev > 0 {
                            let _ = write!(std::io::stdout(), "\x1b[{}A\r\x1b[J", prev);
                            prev = 0;
                        }
                        let _ = write!(
                            std::io::stdout(),
                            "\r  {} {}\r\n",
                            style(pick(lang, "Browser link:", "Browser-Link:", "Enlace del navegador:"), "2", color),
                            authorize_url
                        );
                        let _ = std::io::stdout().flush();
                    }
                }
                OAuthUiEvent::Step(LoginStep::WaitingForBrowser) => stage = stage.max(1),
                OAuthUiEvent::Step(LoginStep::ExchangingCode) => stage = stage.max(2),
                OAuthUiEvent::Step(LoginStep::Verified(_)) => stage = 3,
                OAuthUiEvent::Done(r) => {
                    final_res = Some(r);
                }
            }
        }
        if let Some(res) = final_res.take() {
            drop(_raw);
            if switch_device {
                return Err("switch_device".to_string());
            }
            if let Ok(ref sess) = res {
                let reloaded = penelope_core::config::load(&ctx.root);
                if reloaded.cfg.get("onboarding").is_some() {
                    ctx.cfg["onboarding"] = reloaded.cfg["onboarding"].clone();
                } else {
                    ctx.cfg["onboarding"] = serde_json::json!({
                        "account": "connected",
                        "email": sess.email,
                        "plan": sess.plan,
                        "site": sess.site,
                    });
                }
                celebrate_connected(ctx, sess, color);
            }
            return res;
        }

        let spin = if reduced { "·" } else { SPINNER[tick % SPINNER.len()] };
        let cols = term_cols().min(72);
        let rows = render_oauth_lines(stage, spin, color, cols, lang);
        prev = draw_block(&rows, prev);
        tick = tick.wrapping_add(1);

        if event::poll(Duration::from_millis(80)).unwrap_or(false) {
            if let Ok(Event::Key(k)) = event::read() {
                let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
                if k.code == KeyCode::Esc || k.code == KeyCode::Char('q') || ctrl_c {
                    cancel.store(true, Ordering::SeqCst);
                } else if matches!(k.code, KeyCode::Char('d') | KeyCode::Char('D')) {
                    switch_device = true;
                    cancel.store(true, Ordering::SeqCst);
                }
            }
        }
    }
}

enum DeviceUiEvent {
    Prompt { uri: String, code: String },
    Done(Result<AccountSession, String>),
}

/// Runs animated RFC 8628 device-code sign-in for headless / SSH or explicit selection.
fn run_device_animated(ctx: &mut Ctx, site_override: Option<&str>) -> Result<AccountSession, String> {
    let color = color_enabled();
    let reduced = reduced_motion(ctx);
    let lang = i18n::of(&ctx.cfg);
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<DeviceUiEvent>();
    let mut worker_ctx = ctx.clone();
    let site_owned = site_override.map(str::to_string);
    let worker_cancel = cancel.clone();

    std::thread::spawn(move || {
        let tx_prompt = tx.clone();
        let res = cloud::login_device_account(
            &mut worker_ctx,
            site_owned.as_deref(),
            Some(worker_cancel.as_ref()),
            |uri, code| {
                let _ = tx_prompt.send(DeviceUiEvent::Prompt {
                    uri: uri.to_string(),
                    code: code.to_string(),
                });
            },
            || {},
        );
        let _ = tx.send(DeviceUiEvent::Done(res));
    });

    let _raw = RawTerm::enter();
    let mut verify_uri = String::new();
    let mut user_code = String::new();
    let mut tick = 0usize;
    let mut prev = 0usize;
    let mut final_res: Option<Result<AccountSession, String>> = None;

    loop {
        while let Ok(ev) = rx.try_recv() {
            match ev {
                DeviceUiEvent::Prompt { uri, code } => {
                    verify_uri = uri;
                    user_code = code;
                }
                DeviceUiEvent::Done(r) => {
                    final_res = Some(r);
                }
            }
        }
        if let Some(res) = final_res.take() {
            drop(_raw);
            if let Ok(ref sess) = res {
                ctx.cfg["onboarding"] = serde_json::json!({
                    "account": "connected",
                    "email": sess.email,
                    "plan": sess.plan,
                    "site": sess.site,
                });
                celebrate_connected(ctx, sess, color);
            }
            return res;
        }

        let spin = if reduced { "·" } else { ORB_FRAMES[tick % ORB_FRAMES.len()] };
        let cols = term_cols().min(72);
        let rows = render_device_lines(&verify_uri, &user_code, spin, color, cols, lang);
        prev = draw_block(&rows, prev);
        tick = tick.wrapping_add(1);

        if event::poll(Duration::from_millis(90)).unwrap_or(false) {
            if let Ok(Event::Key(k)) = event::read() {
                let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
                if k.code == KeyCode::Esc || k.code == KeyCode::Char('q') || ctrl_c {
                    cancel.store(true, Ordering::SeqCst);
                }
            }
        }
    }
}

/// Shows the interactive animated terminal login gate until the user signs in or aborts.
pub fn show_login_gate(ctx: &mut Ctx, initial_site: Option<&str>) -> Result<(), String> {
    let color = color_enabled();
    let reduced = reduced_motion(ctx);
    let lang = i18n::of(&ctx.cfg);
    let mut site_override = initial_site.map(str::to_string);
    let mut selected = 0usize;
    let mut error: Option<String> = None;

    loop {
        let active_site = cloud::site_url(ctx, site_override.as_deref());
        let cols = term_cols();
        let raw = RawTerm::enter();
        if raw.is_none() {
            // Fallback if terminal refuses raw mode: attempt browser OAuth directly.
            let _ = run_oauth_animated(ctx, site_override.as_deref())?;
            return Ok(());
        }

        let mut prev = 0usize;
        for glyph in if reduced { &["◈"][..] } else { INTRO_GLYPHS } {
            let lines = render_gate_lines(&active_site, selected, glyph, error.as_deref(), color, cols, lang);
            prev = draw_block(&lines, prev);
            if !reduced {
                std::thread::sleep(Duration::from_millis(45));
            }
        }

        enum Action {
            OAuth,
            Device,
            EditSite,
            Abort,
        }

        let mut tick = 0usize;
        let action = loop {
            let glyph = if reduced { "◈" } else { ORB_FRAMES[(tick / 3) % ORB_FRAMES.len()] };
            let lines = render_gate_lines(&active_site, selected, glyph, error.as_deref(), color, term_cols(), lang);
            prev = draw_block(&lines, prev);
            tick = tick.wrapping_add(1);

            if event::poll(Duration::from_millis(120)).unwrap_or(false) {
                if let Ok(Event::Key(k)) = event::read() {
                    error = None;
                    let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
                    match k.code {
                        KeyCode::Up | KeyCode::Char('k') => selected = selected.saturating_sub(1),
                        KeyCode::Down | KeyCode::Char('j') => selected = (selected + 1).min(1),
                        KeyCode::Char('1') => break Action::OAuth,
                        KeyCode::Char('2') => break Action::Device,
                        KeyCode::Char('u') | KeyCode::Char('U') => break Action::EditSite,
                        KeyCode::Esc | KeyCode::Char('q') => break Action::Abort,
                        _ if ctrl_c => break Action::Abort,
                        KeyCode::Enter => {
                            break match selected {
                                0 => Action::OAuth,
                                _ => Action::Device,
                            };
                        }
                        _ => {}
                    }
                }
            }
        };

        drop(raw);
        println!();

        match action {
            Action::Abort => return Err(pick(lang, "Sign-in cancelled.", "Anmeldung abgebrochen.", "Inicio de sesión cancelado.").to_string()),
            Action::EditSite => {
                if let Some(next_url) = prompt_site_url(&active_site, lang) {
                    site_override = Some(next_url);
                }
            }
            Action::OAuth => match run_oauth_animated(ctx, site_override.as_deref()) {
                Ok(_) => return Ok(()),
                Err(e) if e == "switch_device" => match run_device_animated(ctx, site_override.as_deref()) {
                    Ok(_) => return Ok(()),
                    Err(err) => error = Some(err),
                },
                Err(e) => error = Some(e),
            },
            Action::Device => match run_device_animated(ctx, site_override.as_deref()) {
                Ok(_) => return Ok(()),
                Err(e) => error = Some(e),
            },
        }
    }
}

/// The account check before Penelope starts: signed in, and not locked by the account server. With `ask` a terminal
/// shows the sign-in screen; without it the text says how to sign in.
pub fn require_account(ask: bool) -> Result<(), String> {
    let mut answer = release::require();
    if ask && answer == Err(Refusal::SignIn) && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        let mut home = penelope_core::config::load(&penelope_core::platform::penelope_home());
        show_login_gate(&mut home, None)?;
        answer = release::require();
    }
    answer.map_err(|refusal| {
        let config = cloud::user_config().unwrap_or(serde_json::Value::Null);
        refusal.text(i18n::of(&config))
    })
}

/// Interactive `penelope login laertes [--device] [--site URL]` command handler.
pub fn login_laertes_cli(ctx: &mut Ctx, args: &[String]) -> Result<String, String> {
    let device = args.iter().any(|a| a == "--device");
    let site = args
        .windows(2)
        .find(|w| w[0] == "--site")
        .map(|w| w[1].clone())
        .or_else(|| args.iter().find_map(|a| a.strip_prefix("--site=").map(str::to_string)));
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return penelope_core::auth::login("laertes");
    }
    let session = if device {
        run_device_animated(ctx, site.as_deref())?
    } else {
        match run_oauth_animated(ctx, site.as_deref()) {
            Ok(s) => s,
            Err(e) if e == "switch_device" => run_device_animated(ctx, site.as_deref())?,
            Err(e) => return Err(e),
        }
    };
    Ok(cloud::signed_in_line(&session, i18n::of(&ctx.cfg)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LANGS: [Lang; 3] = [Lang::En, Lang::De, Lang::Es];

    fn session() -> AccountSession {
        AccountSession { email: "ann@example.com".into(), plan: "pro".into(), site: cloud::DEFAULT_URL.into(), name: "Ann".into() }
    }

    /// Every text of the account window and its two sign-in flows in one language.
    fn all_texts(lang: Lang) -> String {
        let mut lines = render_gate_lines(cloud::DEFAULT_URL, 0, "◈", None, false, 80, lang);
        lines.extend(render_oauth_lines(1, "·", false, 72, lang));
        lines.extend(render_device_lines("", "", "·", false, 72, lang));
        lines.extend(render_device_lines("https://example.com/device", "ABCD-EFGH", "·", false, 72, lang));
        lines.push(connected_line(&session(), lang));
        lines.push(cloud::signed_in_line(&session(), lang));
        lines.join("\n")
    }

    #[test]
    fn render_gate_produces_compact_rounded_box() {
        for (lang, account, code) in [
            (Lang::En, "Sign in with Laertes account", "Sign in with one-time code"),
            (Lang::De, "Mit Laertes-Konto anmelden", "Mit Einmalcode anmelden"),
            (Lang::Es, "Entrar con tu cuenta de Laertes", "Entrar con código de un solo uso"),
        ] {
            let lines = render_gate_lines(cloud::DEFAULT_URL, 0, "◈", None, false, 80, lang);
            assert!(lines.first().unwrap().starts_with("╭─"));
            assert!(lines.last().unwrap().starts_with("╰─"));
            assert!(lines.iter().any(|l| l.contains(account)), "{:?}", lines);
            assert!(lines.iter().any(|l| l.contains(code)), "{:?}", lines);
            assert!(!lines.iter().any(|l| l.contains("[3]")), "there is no way in without an account");
        }
    }

    #[test]
    fn every_line_of_the_account_window_fits_its_width_in_every_language() {
        for lang in LANGS {
            for line in render_gate_lines(cloud::DEFAULT_URL, 0, "◈", None, false, 80, lang) {
                assert!(line.chars().count() <= 72, "{:?}: {} characters: {}", lang, line.chars().count(), line);
            }
        }
    }

    #[test]
    fn the_english_account_window_has_no_german_text() {
        let (en, de) = (all_texts(Lang::En), all_texts(Lang::De));
        assert!(!en.contains(['ä', 'ö', 'ü', 'ß', 'Ä', 'Ö', 'Ü']), "{}", en);
        for word in ["Konto", "anmelden", "Anmeldung", "angemeldet", "empfohlen", "abbrechen", "Verbunden", "Warte", "Sitzung", "angefordert"] {
            assert!(!en.contains(word), "'{}' in the English texts:\n{}", word, en);
            assert!(de.contains(word), "'{}' is missing in the German texts:\n{}", word, de);
        }
    }
}
