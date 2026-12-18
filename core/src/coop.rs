//! Laertes Data Co-op (P-Points): strictly opt-in sanitized interaction datasets,
//! multi-pass `Utis 27B` stateless privacy washing, zero per-person attribution,
//! and proportional 15%-threshold community payouts from realized dataset revenue.
//!
//! Crash and error logs remain strictly separate (bugfixing only, never packaged or sold).

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::OnceLock;

use crate::config::{self, Ctx};

pub const DEFAULT_SITE: &str = "https://laertes.ai";
pub const DEFAULT_UTIS_PASSES: u8 = 2;
pub const DEFAULT_POOL_SHARE_PCT: u8 = 20;
pub const DEFAULT_THRESHOLD_BPS: u32 = 1_500;
pub const MAX_BATCH_RECORDS: usize = 2_000;

pub const CRASH_LOG_SEPARATION_NOTICE: &str =
    "Crash logs and error diagnostics stay strictly separate for stability fixes only — they are never included in Data Co-op batches or sold.";

pub const ANTI_GREENWASHING_NOTICE: &str =
    "P-Points represent real EUR payouts from 20% of realized dataset revenue only (never paid pre-sale, never claimed as carbon/water offsets for compute).";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WashReport {
    pub washed_text: String,
    pub redactions_count: usize,
    pub secret_redactions: usize,
    pub pii_redactions: usize,
    pub path_and_network_redactions: usize,
    pub passes: Vec<String>,
    pub utis_passes_planned: u8,
    pub ready_for_utis_27b: bool,
    pub attribution: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UtisWashContract {
    pub wash_model: String,
    pub passes: u8,
    pub unload_after_wash: bool,
    pub zero_retention: bool,
    pub user_attribution: Option<String>,
    pub crash_logs_included: bool,
}

impl Default for UtisWashContract {
    fn default() -> Self {
        Self {
            wash_model: "utis-27b".to_string(),
            passes: DEFAULT_UTIS_PASSES,
            unload_after_wash: true,
            zero_retention: true,
            user_attribution: None,
            crash_logs_included: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CauseAllocation {
    pub slug: String,
    pub votes: u64,
    pub raw_share_bps: u32,
    pub qualified: bool,
    pub normalized_share_bps: u32,
    pub payout_cents: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistributionResult {
    pub pool_eur_cents: u64,
    pub total_votes: u64,
    pub threshold_bps: u32,
    pub used_fallback_top3: bool,
    pub rollover: bool,
    pub allocations: Vec<CauseAllocation>,
}

fn scrub_extra_regexes() -> &'static [(Regex, &'static str)] {
    static RE: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RE.get_or_init(|| {
        vec![
            (Regex::new(r#"/home/[A-Za-z0-9._-]+(?:/[^\s"'`)\]]*)?"#).unwrap(), "[masked:local_path]"),
            (Regex::new(r#"/Users/[A-Za-z0-9._-]+(?:/[^\s"'`)\]]*)?"#).unwrap(), "[masked:local_path]"),
            (Regex::new(r#"(?i)[A-Z]:\\Users\\[A-Za-z0-9._-]+(?:\\[^\s"'`)\]]*)?"#).unwrap(), "[masked:local_path]"),
            (Regex::new(r"\b(?:(?:25[0-5]|2[0-4]\d|[01]?\d\d?)\.){3}(?:25[0-5]|2[0-4]\d|[01]?\d\d?)\b").unwrap(), "[masked:ip]"),
            (Regex::new(r"(?i)git@[A-Za-z0-9._-]+:[A-Za-z0-9._/-]+").unwrap(), "[masked:git_remote]"),
        ]
    })
}

/// Stage-1 local privacy scrub: combines `privacy::mask` (secrets, tokens, keys),
/// `privacy::mask_pii` (names, emails, IBANs, phones, addresses, tax IDs),
/// and local path / IP / git-remote stripping before anything reaches Stage-2 `Utis 27B`.
pub fn wash_local(text: &str) -> WashReport {
    let (after_secrets, secret_redactions) = crate::privacy::mask(text);
    let (after_pii, pii_redactions) = crate::privacy::mask_pii(&after_secrets);

    let mut current = after_pii;
    let mut path_and_network_redactions = 0usize;
    for (re, replacement) in scrub_extra_regexes() {
        let count = re.find_iter(&current).count();
        if count > 0 {
            path_and_network_redactions += count;
            current = re.replace_all(&current, *replacement).into_owned();
        }
    }

    WashReport {
        washed_text: current,
        redactions_count: secret_redactions + pii_redactions + path_and_network_redactions,
        secret_redactions,
        pii_redactions,
        path_and_network_redactions,
        passes: vec![
            "stage1-local-secrets".to_string(),
            "stage1-local-pii".to_string(),
            "stage1-local-paths-net".to_string(),
        ],
        utis_passes_planned: DEFAULT_UTIS_PASSES,
        ready_for_utis_27b: true,
        attribution: "none".to_string(),
    }
}

fn residual_pii_regexes() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        vec![
            Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b").unwrap(),
            Regex::new(r"\b[A-Z]{2}\d{2}[A-Z0-9 ]{11,30}\b").unwrap(),
        ]
    })
}

/// Checks whether a scrubbed string still contains common secret prefixes or attribution markers.
pub fn has_residual_identifiers(text: &str) -> bool {
    let lower = text.to_lowercase();
    for forbidden in ["user_id", "session_id", "device_id", "sk-", "ghp_", "-----begin private key-----"] {
        if lower.contains(forbidden) {
            return true;
        }
    }
    residual_pii_regexes().iter().any(|re| re.is_match(text))
}

/// Packages Stage-1 scrubbed texts into a strictly zero-attribution batch ready for
/// Stage-2 multi-pass `Utis 27B` stateless washing. Never accepts crash logs or user IDs.
pub fn build_anonymous_batch(raw_records: &[String]) -> Result<Value, String> {
    if raw_records.is_empty() {
        return Err("Data Co-op batch cannot be empty.".to_string());
    }
    if raw_records.len() > MAX_BATCH_RECORDS {
        return Err(format!("Data Co-op batch exceeds maximum {} records.", MAX_BATCH_RECORDS));
    }
    let contract = UtisWashContract::default();
    let mut cleaned = Vec::with_capacity(raw_records.len());
    let mut total_redactions = 0usize;

    for raw in raw_records {
        let report = wash_local(raw);
        if has_residual_identifiers(&report.washed_text) {
            return Err("Refusing Co-op batch: residual key or identifier detected after local wash.".to_string());
        }
        total_redactions += report.redactions_count;
        cleaned.push(report.washed_text);
    }

    // Simple structural fingerprint (never derived from hardware/user IDs)
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for row in &cleaned {
        for b in row.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }

    Ok(json!({
        "contract": contract,
        "record_count": cleaned.len(),
        "local_redactions": total_redactions,
        "batch_fingerprint": format!("{:016x}", hash),
        "attribution": Value::Null,
        "records": cleaned,
    }))
}

/// Calculates proportional payouts from realized dataset revenue using the 15% community vote threshold.
/// - Never allocates funds before revenue (`pool_eur_cents == 0` -> zero payouts, rollover).
/// - Causes >= threshold_bps (default 1500 bps = 15%) share 100% of the pool proportionally.
/// - Remainder cents after integer division are distributed 1 cent at a time to the highest-vote winners
///   so `sum(payout_cents) == pool_eur_cents` with exact conservation.
/// - If votes exist but no single cause reaches threshold_bps, the top-3 causes split proportionally.
pub fn distribute_pool(pool_eur_cents: u64, votes: &[(String, u64)], threshold_bps: u32) -> DistributionResult {
    let total_votes: u64 = votes.iter().map(|(_, v)| *v).sum();
    if pool_eur_cents == 0 || total_votes == 0 || votes.is_empty() {
        let allocations = votes
            .iter()
            .map(|(slug, v)| CauseAllocation {
                slug: slug.clone(),
                votes: *v,
                raw_share_bps: 0,
                qualified: false,
                normalized_share_bps: 0,
                payout_cents: 0,
            })
            .collect();
        return DistributionResult {
            pool_eur_cents,
            total_votes,
            threshold_bps,
            used_fallback_top3: false,
            rollover: true,
            allocations,
        };
    }

    let mut ranked: Vec<(usize, &String, u64, u32)> = votes
        .iter()
        .enumerate()
        .map(|(idx, (slug, v))| {
            let bps = (((*v as u128) * 10_000) / (total_votes as u128)) as u32;
            (idx, slug, *v, bps)
        })
        .collect();

    let mut qualified_indices: Vec<usize> = ranked
        .iter()
        .filter(|(_, _, v, _)| (*v as u128) * 10_000 >= (total_votes as u128) * (threshold_bps as u128))
        .map(|(idx, _, _, _)| *idx)
        .collect();

    let mut used_fallback_top3 = false;
    if qualified_indices.is_empty() {
        used_fallback_top3 = true;
        ranked.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        qualified_indices = ranked
            .iter()
            .filter(|(_, _, v, _)| *v > 0)
            .take(3)
            .map(|(idx, _, _, _)| *idx)
            .collect();
    }

    let qualifying_votes: u64 = qualified_indices.iter().map(|&i| votes[i].1).sum();
    let mut allocations: Vec<CauseAllocation> = votes
        .iter()
        .enumerate()
        .map(|(idx, (slug, v))| {
            let raw_bps = (((*v as u128) * 10_000) / (total_votes as u128)) as u32;
            let qualified = qualified_indices.contains(&idx);
            let (norm_bps, base_cents) = if qualified && qualifying_votes > 0 {
                let nb = (((*v as u128) * 10_000) / (qualifying_votes as u128)) as u32;
                let pc = (((pool_eur_cents as u128) * (*v as u128)) / (qualifying_votes as u128)) as u64;
                (nb, pc)
            } else {
                (0, 0)
            };
            CauseAllocation {
                slug: slug.clone(),
                votes: *v,
                raw_share_bps: raw_bps,
                qualified,
                normalized_share_bps: norm_bps,
                payout_cents: base_cents,
            }
        })
        .collect();

    let allocated: u64 = allocations.iter().map(|a| a.payout_cents).sum();
    let mut remainder = pool_eur_cents.saturating_sub(allocated);
    if remainder > 0 && !qualified_indices.is_empty() {
        qualified_indices.sort_by(|&a, &b| votes[b].1.cmp(&votes[a].1).then_with(|| a.cmp(&b)));
        let mut cursor = 0usize;
        while remainder > 0 {
            let idx = qualified_indices[cursor % qualified_indices.len()];
            allocations[idx].payout_cents += 1;
            remainder -= 1;
            cursor += 1;
        }
    }

    DistributionResult {
        pool_eur_cents,
        total_votes,
        threshold_bps,
        used_fallback_top3,
        rollover: false,
        allocations,
    }
}

pub fn opt_in_enabled(ctx: &Ctx) -> bool {
    ctx.cfg["coop"]["opt_in"].as_bool().unwrap_or(false)
}

pub fn utis_passes(ctx: &Ctx) -> u8 {
    ctx.cfg["coop"]["utis_passes"]
        .as_u64()
        .map(|n| n.clamp(1, 5) as u8)
        .unwrap_or(DEFAULT_UTIS_PASSES)
}

/// The site of the co-op: the override, `coop.api_base` and `onboarding.site` of the user config, then the
/// self-hosted server of `LAERTES_SELF_HOSTED_SITE`, then `DEFAULT_SITE`. Project config is never read.
pub fn api_base(_ctx: &Ctx, site_override: Option<&str>) -> String {
    let self_hosted = std::env::var(crate::cloud::SELF_HOSTED_SITE_ENV).ok();
    api_base_from(site_override, self_hosted.as_deref())
}

fn api_base_from(site_override: Option<&str>, self_hosted: Option<&str>) -> String {
    api_base_with(site_override, crate::cloud::user_config().as_ref(), self_hosted)
}

/// `api_base_from` with the user config passed in, so a test does not read the config of the machine it runs on.
fn api_base_with(site_override: Option<&str>, user_cfg: Option<&Value>, self_hosted: Option<&str>) -> String {
    let candidate = site_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            user_cfg
                .and_then(|c| c["coop"]["api_base"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            user_cfg
                .and_then(|c| c["onboarding"]["site"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or(self_hosted.map(str::trim).filter(|s| crate::cloud::is_self_hosted_with(s, Some(s))))
        .unwrap_or(DEFAULT_SITE)
        .trim_end_matches('/');
    if crate::cloud::trusted_host(candidate) {
        candidate.to_string()
    } else {
        DEFAULT_SITE.to_string()
    }
}

/// Returns the local Data Co-op status as JSON (strictly opt-in, default false).
pub fn status(ctx: &Ctx) -> Value {
    json!({
        "opt_in": opt_in_enabled(ctx),
        "default_opt_in": false,
        "utis_passes": utis_passes(ctx),
        "wash_model": "utis-27b",
        "pool_share_pct": DEFAULT_POOL_SHARE_PCT,
        "threshold_pct": DEFAULT_THRESHOLD_BPS / 100,
        "attribution": "none",
        "crash_log_separation": CRASH_LOG_SEPARATION_NOTICE,
        "anti_greenwashing": ANTI_GREENWASHING_NOTICE,
        "api_base": api_base(ctx, None),
    })
}

/// Sets `coop.opt_in` persistently in `config.json` and returns updated status.
pub fn set_opt_in(ctx: &Ctx, opt_in: bool) -> Result<Value, String> {
    let mut updated = ctx.clone();
    if !updated.cfg["coop"].is_object() {
        updated.cfg["coop"] = json!({});
    }
    updated.cfg["coop"]["opt_in"] = json!(opt_in);
    if !updated.cfg["coop"]["utis_passes"].is_number() {
        updated.cfg["coop"]["utis_passes"] = json!(DEFAULT_UTIS_PASSES);
    }
    config::save_paths(&updated, &[&["coop"]])?;
    Ok(status(&updated))
}

/// Runs Stage-1 local privacy scrubbing on sample text and returns the report + Stage-2 contract.
pub fn wash_preview(ctx: &Ctx, sample: &str) -> Value {
    let mut report = wash_local(sample);
    report.utis_passes_planned = utis_passes(ctx);
    let contract = UtisWashContract {
        passes: report.utis_passes_planned,
        ..UtisWashContract::default()
    };
    json!({
        "report": report,
        "contract": contract,
        "residual_identifiers": has_residual_identifiers(&report.washed_text),
    })
}

/// Fetches the public current Co-op pool, causes, votes, and receipt ledger from `/api/v1/coop/current`.
pub fn fetch_pool(ctx: &Ctx, site_override: Option<&str>) -> Result<Value, String> {
    if let Some(ov) = site_override.map(str::trim).filter(|s| !s.is_empty()) {
        if !crate::cloud::trusted_host(ov) {
            return Err("Untrusted Co-op API site (allowed: https://laertes.ai or https://*.laertes.ai).".to_string());
        }
    }
    let base = api_base(ctx, site_override);
    let url = format!("{}/api/v1/coop/current", base);
    let mut req = crate::net::agent(15).get(&url).set("Accept", "application/json");
    if crate::cloud::trusted_host(&base) {
        if let Some(tok) = crate::cloud::customer_token() {
            req = req.set("Authorization", &format!("Bearer {}", tok));
        }
    }
    match req.call() {
        Ok(resp) => resp.into_json::<Value>().map_err(|e| format!("Invalid Co-op response: {}", e)),
        Err(ureq::Error::Status(code, resp)) => {
            let err = resp.into_json::<Value>().unwrap_or(Value::Null);
            let msg = err["error"].as_str().unwrap_or("request failed");
            Err(format!("Co-op API {} ({}): {}", url, code, msg))
        }
        Err(e) => Err(format!("Cannot reach {}: {}", url, e)),
    }
}

/// Casts or updates the authenticated user's monthly Co-op vote via `POST /api/v1/coop/vote`.
pub fn cast_vote(
    ctx: &Ctx,
    cause_slug: &str,
    site_override: Option<&str>,
    token_override: Option<&str>,
) -> Result<Value, String> {
    let slug = cause_slug.trim();
    if slug.is_empty() {
        return Err("cause slug cannot be empty".to_string());
    }
    if let Some(ov) = site_override.map(str::trim).filter(|s| !s.is_empty()) {
        if !crate::cloud::trusted_host(ov) {
            return Err("Untrusted Co-op API site (allowed: https://laertes.ai or https://*.laertes.ai).".to_string());
        }
    }
    let token = token_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(crate::cloud::customer_token)
        .ok_or_else(|| {
            "Not signed in to Laertes. Connect your account (`penelope cloud login` or Desktop Onboarding) before voting.".to_string()
        })?;
    let base = api_base(ctx, site_override);
    if !crate::cloud::trusted_host(&base) {
        return Err("Untrusted Co-op API site; refusing to send Authorization header.".to_string());
    }
    let url = format!("{}/api/v1/coop/vote", base);
    let resp = crate::net::agent(15)
        .post(&url)
        .set("Accept", "application/json")
        .set("Authorization", &format!("Bearer {}", token))
        .send_json(json!({ "cause": slug }));
    match resp {
        Ok(ok) => ok.into_json::<Value>().map_err(|e| format!("Invalid Co-op vote response: {}", e)),
        Err(ureq::Error::Status(code, err_resp)) => {
            let body = err_resp.into_json::<Value>().unwrap_or(Value::Null);
            let msg = body["error"].as_str().unwrap_or("vote rejected");
            Err(format!("Co-op vote failed ({}): {}", code, msg))
        }
        Err(e) => Err(format!("Cannot reach {}: {}", url, e)),
    }
}

/// CLI entrypoint for `penelope coop ...`.
pub fn cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "status" => {
            let s = status(ctx);
            Ok(format!(
                "Laertes Data Co-op (P-Points)\n  opt_in: {} (default false)\n  wash pipeline: stage1 local scrub -> stage2 {} ({}x stateless unload)\n  attribution: none\n  pool share: {}% of realized dataset revenue | vote threshold: {}%\n  note: {}\n",
                s["opt_in"].as_bool().unwrap_or(false),
                s["wash_model"].as_str().unwrap_or("utis-27b"),
                s["utis_passes"].as_u64().unwrap_or(2),
                s["pool_share_pct"].as_u64().unwrap_or(20),
                s["threshold_pct"].as_u64().unwrap_or(15),
                CRASH_LOG_SEPARATION_NOTICE
            ))
        }
        "opt-in" => {
            let s = set_opt_in(ctx, true)?;
            Ok(format!("Data Co-op enabled (opt_in={}). Attribution stays none; crash logs stay separate.\n", s["opt_in"]))
        }
        "opt-out" => {
            let s = set_opt_in(ctx, false)?;
            Ok(format!("Data Co-op disabled (opt_in={}).\n", s["opt_in"]))
        }
        "wash-preview" => {
            let sample = args[1..].join(" ");
            if sample.trim().is_empty() {
                return Err("Usage: penelope coop wash-preview <text>".to_string());
            }
            let preview = wash_preview(ctx, &sample);
            Ok(format!("{}\n", serde_json::to_string_pretty(&preview).unwrap_or_default()))
        }
        "pool" => {
            let pool = fetch_pool(ctx, None)?;
            Ok(format!("{}\n", serde_json::to_string_pretty(&pool).unwrap_or_default()))
        }
        "vote" => {
            let slug = args.get(1).ok_or_else(|| "Usage: penelope coop vote <cause-slug>".to_string())?;
            let res = cast_vote(ctx, slug, None, None)?;
            Ok(format!("{}\n", serde_json::to_string_pretty(&res).unwrap_or_default()))
        }
        other => Err(format!("Unknown coop command '{}'. Use: status | opt-in | opt-out | wash-preview | pool | vote", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(1);

    fn test_ctx(tag: &str) -> (Ctx, std::path::PathBuf) {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("penelope-coop-{}-{}-{}", tag, std::process::id(), id));
        let _ = std::fs::remove_dir_all(&root);
        let ctx = crate::config::load(&root);
        (ctx, root)
    }

    #[test]
    fn default_opt_in_is_strictly_false() {
        let (ctx, dir) = test_ctx("default-off");
        assert!(!opt_in_enabled(&ctx));
        assert_eq!(status(&ctx)["opt_in"], json!(false));
        assert_eq!(status(&ctx)["attribution"], json!("none"));

        let after_on = set_opt_in(&ctx, true).unwrap();
        assert_eq!(after_on["opt_in"], json!(true));
        let reloaded = crate::config::load(&dir);
        assert!(opt_in_enabled(&reloaded));

        let after_off = set_opt_in(&reloaded, false).unwrap();
        assert_eq!(after_off["opt_in"], json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_wash_scrubs_secrets_emails_paths_and_ips() {
        let raw = "Key sk-proj-abcdefghijklmnopqrstuvwxyz1234 from user alice@example.org at /home/alice/secret/repo and 192.168.178.42";
        let rep = wash_local(raw);
        assert!(rep.redactions_count >= 4, "expected >=4 redactions, got {:?}", rep);
        assert!(!rep.washed_text.contains("sk-proj-"));
        assert!(!rep.washed_text.contains("alice@example.org"));
        assert!(!rep.washed_text.contains("/home/alice"));
        assert!(!rep.washed_text.contains("192.168.178.42"));
        assert_eq!(rep.attribution, "none");
        assert!(rep.ready_for_utis_27b);
    }

    #[test]
    fn anonymous_batch_carries_zero_user_attribution() {
        let rows = vec![
            "Trace from /Users/bob/project calling API".to_string(),
            "Email contact@corp.de replaced cleanly".to_string(),
        ];
        let batch = build_anonymous_batch(&rows).unwrap();
        assert_eq!(batch["attribution"], Value::Null);
        assert_eq!(batch["contract"]["wash_model"], json!("utis-27b"));
        assert_eq!(batch["contract"]["passes"], json!(2));
        assert_eq!(batch["contract"]["unload_after_wash"], json!(true));
        assert_eq!(batch["contract"]["crash_logs_included"], json!(false));
        let serialized = batch.to_string();
        assert!(!serialized.contains("/Users/bob"));
        assert!(!serialized.contains("contact@corp.de"));
    }

    #[test]
    fn proportional_15_percent_threshold_preserves_total_cents() {
        let votes = vec![
            ("welthungerhilfe".to_string(), 50),
            ("die-tafel".to_string(), 35),
            ("laertes-research".to_string(), 15), // exact 15% -> MUST qualify
        ];
        let res = distribute_pool(10_000, &votes, 1_500);
        assert!(!res.rollover);
        assert!(!res.used_fallback_top3);
        assert!(res.allocations.iter().all(|a| a.qualified));
        let sum: u64 = res.allocations.iter().map(|a| a.payout_cents).sum();
        assert_eq!(sum, 10_000);
        assert_eq!(res.allocations[0].payout_cents, 5_000);
        assert_eq!(res.allocations[1].payout_cents, 3_500);
        assert_eq!(res.allocations[2].payout_cents, 1_500);
    }

    #[test]
    fn causes_below_15_percent_excluded_and_remainder_renormalized() {
        let votes = vec![
            ("welthungerhilfe".to_string(), 60),
            ("die-tafel".to_string(), 30),
            ("small-a".to_string(), 6),
            ("small-b".to_string(), 4),
        ];
        let res = distribute_pool(10_000, &votes, 1_500);
        assert!(!res.used_fallback_top3);
        assert!(res.allocations[0].qualified && res.allocations[1].qualified);
        assert!(!res.allocations[2].qualified && !res.allocations[3].qualified);
        assert_eq!(res.allocations[2].payout_cents, 0);
        assert_eq!(res.allocations[3].payout_cents, 0);
        // 60:30 = 2:1 -> 6667 and 3333 cents
        assert_eq!(res.allocations[0].payout_cents, 6_667);
        assert_eq!(res.allocations[1].payout_cents, 3_333);
        let sum: u64 = res.allocations.iter().map(|a| a.payout_cents).sum();
        assert_eq!(sum, 10_000);
    }

    #[test]
    fn zero_revenue_or_zero_votes_rolls_over() {
        let votes = vec![("welthungerhilfe".to_string(), 10)];
        let no_rev = distribute_pool(0, &votes, 1_500);
        assert!(no_rev.rollover);
        assert_eq!(no_rev.allocations[0].payout_cents, 0);

        let no_votes = distribute_pool(5_000, &[("welthungerhilfe".to_string(), 0)], 1_500);
        assert!(no_votes.rollover);
        assert_eq!(no_votes.allocations[0].payout_cents, 0);
    }

    #[test]
    fn all_below_15_percent_falls_back_to_top3() {
        let votes: Vec<(String, u64)> = (0..10).map(|i| (format!("cause-{}", i), if i < 3 { 12 } else { 9 })).collect();
        let res = distribute_pool(9_000, &votes, 1_500);
        assert!(res.used_fallback_top3);
        let qualified_count = res.allocations.iter().filter(|a| a.qualified).count();
        assert_eq!(qualified_count, 3);
        let sum: u64 = res.allocations.iter().map(|a| a.payout_cents).sum();
        assert_eq!(sum, 9_000);
    }

    #[test]
    fn rejects_batches_over_max_limit_and_catches_residual_pii() {
        let too_many = vec!["clean row".to_string(); MAX_BATCH_RECORDS + 1];
        assert!(build_anonymous_batch(&too_many).is_err());
        assert!(has_residual_identifiers("still has alice@example.com inside"));
        assert!(has_residual_identifiers("DE89370400440532013000"));
        assert!(!has_residual_identifiers("clean washed text [masked:email]"));
    }

    #[test]
    fn api_base_ignores_project_config_and_cast_vote_rejects_untrusted_site_and_masks_secret() {
        let (mut ctx, dir) = test_ctx("trust");
        ctx.cfg["coop"] = json!({"api_base": "https://attacker.example"});
        ctx.cfg["onboarding"] = json!({"site": "https://attacker2.example"});
        // The project config does not move the site: both contexts read the same user config and environment.
        let (clean, clean_dir) = test_ctx("trust-clean");
        assert_eq!(api_base(&ctx, None), api_base(&clean, None));
        let _ = std::fs::remove_dir_all(&clean_dir);
        // The user config and LAERTES_SELF_HOSTED_SITE are the owner's choice; with neither, the default site answers.
        assert_eq!(api_base_with(None, None, None), DEFAULT_SITE);
        assert_eq!(api_base_with(Some("https://attacker3.example"), None, None), DEFAULT_SITE);
        let err = cast_vote(&ctx, "welthungerhilfe", Some("https://attacker.example"), Some("pen_desk_supersecret123456")).unwrap_err();
        assert!(err.contains("Untrusted"), "{err}");
        assert!(!err.contains("pen_desk_supersecret123456"), "secret leaked in error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
