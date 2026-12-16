//! Interactive Codex-style terminal login flow and step animations for Laertes accounts.
//!
//! Runs OAuth 2.0 PKCE S256 via browser loopback (`penelope_core::cloud::login_oauth`),
//! RFC 8628 device-code sign-in for headless/SSH terminals, or explicit Local/BYOK mode
//! (`onboarding.account = "skipped"`). Skips automatically when non-interactive or in tests.

use penelope_core::cloud::{self, AccountSession, LoginStep};
use penelope_core::config::Ctx;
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

/// True only when an interactive user needs the Laertes login prompt before entering the interface.
pub fn should_prompt_login(ctx: &Ctx) -> bool {
    if cfg!(test) || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return false;
    }
    if std::env::var("PENELOPE_SKIP_LOGIN")
        .ok()
        .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
        .unwrap_or(false)
    {
        return false;
    }
    if std::env::var("PENELOPE_FORCE_LOGIN")
        .ok()
        .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
        .unwrap_or(false)
    {
        return true;
    }
    !cloud::has_account_or_local_session(ctx)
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
) -> Vec<String> {
    let w = cols.min(72);
    let inner = w.saturating_sub(2);
    let title = format!(" {} Penelope · Laertes Konto ", glyph);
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
        style("Server:", "2", color),
        style(&clip_plain(site, inner.saturating_sub(11)), "36", color)
    ));
    let options = [
        ("1", "Mit Laertes-Konto anmelden", "Browser-OAuth PKCE · empfohlen"),
        ("2", "Mit Einmalcode anmelden", "Gerätecode für SSH / Headless"),
        ("3", "Lokal / eigener API-Key fortfahren", "Ohne Konto starten"),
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
        lines.push(format!(
            "  {}",
            style(&clip_plain("↑↓ / 1-3 wählen · Enter starten · u Server-URL · Esc abbrechen", inner.saturating_sub(3)), "2", color)
        ));
    }
    lines.push(bottom);
    lines
}

fn prompt_site_url(current: &str) -> Option<String> {
    println!();
    print!("Laertes Server-URL [{}]: ", current);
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
                &clip_plain(
                    &format!("Verbunden als {} · Plan: {}", session.email, session.plan),
                    cols.saturating_sub(6),
                ),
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
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<OAuthUiEvent>();
    let mut worker_ctx = ctx.clone();
    let site_owned = site_override.map(str::to_string);
    let worker_cancel = cancel.clone();

    std::thread::spawn(move || {
        let res = cloud::login_oauth(
            &mut worker_ctx,
            site_owned.as_deref(),
            Duration::from_secs(300),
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
                            style("Browser-Link:", "2", color),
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
        let mark = |done_at: u8, active_at: u8| -> String {
            if stage >= done_at {
                style("✓", "1;32", color)
            } else if stage == active_at {
                style(spin, "1;36", color)
            } else {
                style("·", "2", color)
            }
        };
        let rows = vec![
            format!("  {} {}", style("◈", "1;38;2;217;158;96", color), style("Laertes Browser-Anmeldung", "1;97", color)),
            format!("  {} Lokaler PKCE-Callback bereit", mark(1, 0)),
            format!("  {} Warte auf Bestätigung im Browser …", mark(2, 1)),
            format!("  {} Sitzungs-Token prüfen & sichern", mark(3, 2)),
            format!("  {}", style(&clip_plain("[d] Gerätecode stattdessen · [Esc] abbrechen", cols.saturating_sub(4)), "2", color)),
        ];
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
        let mut rows = vec![format!(
            "  {} {}",
            style(spin, "1;38;2;217;158;96", color),
            style("Laertes Gerätecode-Anmeldung", "1;97", color)
        )];
        if user_code.is_empty() {
            rows.push("  Code wird angefordert …".to_string());
            rows.push(String::new());
        } else {
            rows.push(format!("  URL:  {}", style(&clip_plain(&verify_uri, cols.saturating_sub(10)), "36", color)));
            rows.push(format!("  Code: {}", style(&user_code, "1;38;2;217;158;96", color)));
        }
        rows.push(format!("  {}", style("Bestätigung wird automatisch erkannt · [Esc] abbrechen", "2", color)));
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

/// Shows the interactive animated terminal login gate until the user signs in, picks Local/BYOK, or aborts.
pub fn show_login_gate(ctx: &mut Ctx, initial_site: Option<&str>) -> Result<(), String> {
    let color = color_enabled();
    let reduced = reduced_motion(ctx);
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
            let lines = render_gate_lines(&active_site, selected, glyph, error.as_deref(), color, cols);
            prev = draw_block(&lines, prev);
            if !reduced {
                std::thread::sleep(Duration::from_millis(45));
            }
        }

        enum Action {
            OAuth,
            Device,
            LocalSkip,
            EditSite,
            Abort,
        }

        let mut tick = 0usize;
        let action = loop {
            let glyph = if reduced { "◈" } else { ORB_FRAMES[(tick / 3) % ORB_FRAMES.len()] };
            let lines = render_gate_lines(&active_site, selected, glyph, error.as_deref(), color, term_cols());
            prev = draw_block(&lines, prev);
            tick = tick.wrapping_add(1);

            if event::poll(Duration::from_millis(120)).unwrap_or(false) {
                if let Ok(Event::Key(k)) = event::read() {
                    error = None;
                    let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
                    match k.code {
                        KeyCode::Up | KeyCode::Char('k') => selected = selected.saturating_sub(1),
                        KeyCode::Down | KeyCode::Char('j') => selected = (selected + 1).min(2),
                        KeyCode::Char('1') => break Action::OAuth,
                        KeyCode::Char('2') => break Action::Device,
                        KeyCode::Char('3') => break Action::LocalSkip,
                        KeyCode::Char('u') | KeyCode::Char('U') => break Action::EditSite,
                        KeyCode::Esc | KeyCode::Char('q') => break Action::Abort,
                        _ if ctrl_c => break Action::Abort,
                        KeyCode::Enter => {
                            break match selected {
                                0 => Action::OAuth,
                                1 => Action::Device,
                                _ => Action::LocalSkip,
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
            Action::Abort => return Err("Anmeldung abgebrochen.".to_string()),
            Action::EditSite => {
                if let Some(next_url) = prompt_site_url(&active_site) {
                    site_override = Some(next_url);
                }
            }
            Action::LocalSkip => {
                cloud::skip_onboarding(ctx)?;
                println!("  {} Lokaler Modus aktiv (ohne Laertes-Konto).\n", style("✓", "1;32", color));
                return Ok(());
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

/// Ensures interactive CLI/TUI launches require account login (or explicit Local/BYOK opt-out) first.
pub fn ensure_interactive_login(ctx: &mut Ctx) -> Result<(), String> {
    if !should_prompt_login(ctx) {
        return Ok(());
    }
    show_login_gate(ctx, None)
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
    Ok(format!("laertes: angemeldet als {} · Plan: {} · {}", session.email, session.plan, session.site))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_gate_never_blocks_in_tests_or_non_tty() {
        let ctx = Ctx { root: std::path::PathBuf::from("/nonexistent/.penelope"), cfg: serde_json::json!({}) };
        assert!(!should_prompt_login(&ctx));
    }

    #[test]
    fn render_gate_produces_compact_rounded_box() {
        let lines = render_gate_lines("https://laertes.ai", 0, "◈", None, false, 80);
        assert!(lines.first().unwrap().starts_with("╭─"));
        assert!(lines.last().unwrap().starts_with("╰─"));
        assert!(lines.iter().any(|l| l.contains("Mit Laertes-Konto anmelden")));
        assert!(lines.iter().any(|l| l.contains("Lokal / eigener API-Key")));
    }
}
