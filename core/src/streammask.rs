//! The privacy filter for text that is written piece by piece. A secret can split across two pieces, so a piece never
//! goes out alone: the filter holds the text back up to the next line break (or `WINDOW` characters, cut at a space)
//! and masks the held part with the same filter a finished block passes. What the screen, the scrollback, the API
//! events and the history get is always masked text. The cost is that text appears by line, not by word.
//!
//! Limits: a secret that spans a window cut (a line longer than `WINDOW` characters with the secret on the cut and a
//! space inside it) is not caught here; the finished block, which replaces the pieces, is filtered whole. A private
//! key block is held back until its END line, up to `KEY_MAX` characters.

use crate::config::Ctx;

/// Characters held back without a line break before the held part is masked and let go.
const WINDOW: usize = 400;
/// Characters of an open private key block held back at most.
const KEY_MAX: usize = 20_000;

#[derive(Default)]
pub struct StreamMask {
    held: String,
}

impl StreamMask {
    /// True when the config lets text through unchanged, so nothing needs to be held back.
    fn off(ctx: &Ctx) -> bool {
        // With the filter off, text still waits for its line break while this process holds an MCP token, so a token
        // that splits across two pieces is masked whole.
        (!ctx.cfg["privacy_answers"].as_bool().unwrap_or(true) || ctx.cfg["privacy"].as_str().unwrap_or("rules") == "off")
            && !crate::mcpauth::has_secrets()
    }

    /// Takes a piece. Returns the masked text that may be shown now, if any.
    pub fn push(&mut self, ctx: &Ctx, piece: &str) -> Option<String> {
        if Self::off(ctx) {
            self.held.push_str(piece);
            // Hold back an incomplete `[[...` token across chunks so `policy::restore` never misses split placeholders.
            let safe_end = if let Some(open) = self.held.rfind("[[") {
                if self.held[open..].contains("]]") {
                    self.held.len()
                } else {
                    open
                }
            } else if self.held.ends_with('[') {
                self.held.len() - 1
            } else {
                self.held.len()
            };
            if safe_end == 0 {
                return None;
            }
            let ready: String = self.held.drain(..safe_end).collect();
            return Some(crate::policy::restore(&ready)).filter(|p| !p.is_empty()); // a placeholder of the policy comes back for the person
        }
        self.held.push_str(piece);
        let cut = self.cut()?;
        let ready: String = self.held.drain(..cut).collect();
        Some(crate::tools::guard_answer(ctx, &ready).0).filter(|t| !t.is_empty())
    }

    /// The rest, masked, at the end of the block.
    pub fn flush(&mut self, ctx: &Ctx) -> Option<String> {
        if self.held.is_empty() {
            return None;
        }
        let rest = std::mem::take(&mut self.held);
        if Self::off(ctx) {
            return Some(crate::policy::restore(&rest)).filter(|p| !p.is_empty());
        }
        Some(crate::tools::guard_answer(ctx, &rest).0).filter(|t| !t.is_empty())
    }

    /// Byte length of the part of `held` that may go out, or None to keep holding.
    fn cut(&self) -> Option<usize> {
        let held = &self.held;
        // An open private key block stays whole until its END line.
        let mut limit = held.len();
        if let Some(begin) = held.find("-----BEGIN") {
            let line_start = held[..begin].rfind('\n').map(|i| i + 1).unwrap_or(0);
            if held[begin..].contains("PRIVATE KEY") && !held[begin..].contains("-----END") && held.len() < KEY_MAX {
                limit = line_start;
            }
        }
        let head = &held[..limit];
        if let Some(i) = head.rfind('\n') {
            return Some(i + 1);
        }
        if head.chars().count() > WINDOW {
            let at = head.char_indices().nth(WINDOW).map(|(i, _)| i).unwrap_or(head.len());
            let space = head[..at].rfind(char::is_whitespace).map(|i| i + 1).filter(|i| *i > 0);
            return Some(space.unwrap_or(at));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Ctx {
        let dir = std::env::temp_dir().join(format!("penelope-streammask-{}", std::process::id()));
        crate::config::load(&dir.join(".penelope"))
    }

    fn run(ctx: &Ctx, pieces: &[&str]) -> (Vec<String>, String) {
        let mut mask = StreamMask::default();
        let mut shown = Vec::new();
        for p in pieces {
            if let Some(t) = mask.push(ctx, p) {
                shown.push(t);
            }
        }
        if let Some(t) = mask.flush(ctx) {
            shown.push(t);
        }
        let all = shown.concat();
        (shown, all)
    }

    #[test]
    fn a_secret_split_across_pieces_never_reaches_the_screen_unmasked() {
        let ctx = ctx();
        let secret = "ghp_0123456789abcdefghijABCDEFGHIJ";
        let (shown, all) = run(&ctx, &["The token is gh", "p_0123456789abc", "defghijABCDEFGHIJ for the repo.\nNext", " line stays.\n"]);
        assert!(!all.contains("ghp_") && !all.contains("0123456789abc"), "{:?}", shown);
        assert!(all.contains("[masked:") && all.contains("for the repo.") && all.ends_with("Next line stays.\n"), "{}", all);
        assert!(shown.iter().all(|s| !secret.contains(s.trim()) || s.trim().is_empty() || s.trim().len() < 4), "{:?}", shown);
        // nothing leaves before the line is complete
        let mut mask = StreamMask::default();
        assert!(mask.push(&ctx, "The token is gh").is_none() && mask.push(&ctx, "p_0123456789abcdefghijABCDEFGHIJ").is_none());
        assert!(mask.push(&ctx, " ok\n").unwrap().contains("[masked:"));
        // a long line with no break goes out in masked windows, cut at a space
        let long = format!("{} {}", "word ".repeat(120), "tail");
        let (shown, all) = run(&ctx, &[&long]);
        assert!(shown.len() >= 2 && all.trim_end() == long.trim_end(), "{:?}", shown.len());
        // a private key block is held until its END line
        let (shown, all) = run(&ctx, &["Here:\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\nabcdef\n", "-----END PRIVATE KEY-----\ndone\n"]);
        assert!(!all.contains("MIIEvQ") && !all.contains("abcdef") && all.contains("[masked:private key]") && all.contains("done"), "{:?}", shown);
        // the switch turns the holding off (when no MCP token is stored: a token file with tokens keeps the holding)
        crate::mcpauth::TEST_STORE.with(|p| *p.borrow_mut() = Some(std::env::temp_dir().join(format!("penelope-streammask-none-{}", std::process::id())).join("mcp-oauth.json")));
        let mut off = ctx.clone();
        off.cfg["privacy_answers"] = serde_json::json!(false);
        assert_eq!(StreamMask::default().push(&off, "gh").as_deref(), Some("gh"));

        // Split [[POLICY_...]] placeholder across chunks must still be held until ']]'.
        std::fs::create_dir_all(&off.root).unwrap();
        std::fs::write(
            off.root.join("privacy-policy.json"),
            r#"{"defaults":false,"rules":[{"id":"cust","type":"term","values":["AcmeSecret"],"action":"redact"}]}"#,
        ).unwrap();
        let ph = crate::policy::check_result(&off, "read", "AcmeSecret").unwrap();
        assert!(ph.starts_with("[[POLICY_RULE_"), "{}", ph);
        let split_at = 9.min(ph.len());
        let mut pmask = StreamMask::default();
        assert!(pmask.push(&off, &format!("Hello {}", &ph[..split_at])).is_some()); // "Hello " goes out immediately, "[[POLICY_" stays held
        let rest_out = pmask.push(&off, &format!("{}!", &ph[split_at..])).unwrap();
        assert!(rest_out.contains("AcmeSecret") && !rest_out.contains("[[POLICY_"), "{}", rest_out);
        let _ = std::fs::remove_dir_all(off.root.parent().unwrap());
    }
}
