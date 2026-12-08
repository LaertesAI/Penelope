//! Built-in factory templates & signed starter factories (`P1.3`).
//!
//! `penelope factory new NAME --template repo-check` or `--profile dep-security-audit` copies one into the
//! factory's own profile without requiring a manual file copy. Starter factories are embedded from `factories/`
//! and fail-closed verified against pinned SHA-256 digests (`STARTER_SIGNATURES`).

use serde_json::{json, Value};

pub struct Template {
    pub name: &'static str,
    pub summary: &'static str,
    /// The schedule the template brings when the command gives none.
    pub schedule: &'static str,
    pub signed: bool,
    profile: fn() -> Value,
}

pub const STARTER_FACTORIES: &[(&str, &str, &str, &str, Option<&str>, Option<&str>, &str)] = &[
    (
        "repo-health-check",
        "read-only daily git status, commits and TODO summary",
        "every 24h",
        include_str!("../../factories/repo-health-check/repo-health-check.json"),
        Some("24h"),
        None,
        "f43d2babd4965876b38d12021cf72717cae5e4c74d0bc4682ea4136f2207b684",
    ),
    (
        "dep-security-audit",
        "read-only dependency and CVE manifest audit",
        "every 24h",
        include_str!("../../factories/dep-security-audit/dep-security-audit.json"),
        Some("24h"),
        None,
        "1189a5dd441a6ba0f81fbeb2017d99f77521f7579f8acab652cbf7374b3d8fb6",
    ),
    (
        "nightly-test-fix",
        "worktree-isolated test run & judge-verified minimal fix",
        "daily at 03:00",
        include_str!("../../factories/nightly-test-fix/nightly-test-fix.json"),
        None,
        Some("03:00"),
        "6d42ddf8dd3e30b657a3412b9db070ecb1dcfac8f0d738353c49a4279f5dffdc",
    ),
    (
        "pr-triage-reviewer",
        "read-only PR/diff blast-radius & risk triage",
        "every 6h",
        include_str!("../../factories/pr-triage-reviewer/pr-triage-reviewer.json"),
        Some("6h"),
        None,
        "9c24008b0f963d0514a10049fd882bd76f088ebca4dffff9e8c34aab843e1408",
    ),
    (
        "dsgvo-repo-scanner",
        "read-only DSGVO/PII & secret leak repository scanner",
        "every 24h",
        include_str!("../../factories/dsgvo-repo-scanner/dsgvo-repo-scanner.json"),
        Some("24h"),
        None,
        "99b77923c2b5fffcd1166659c68561fc8892f50b4fd35604cebee710d7571f77",
    ),
    (
        "docs-sync",
        "worktree-isolated README/docs vs CLI/commit drift sync",
        "every 24h",
        include_str!("../../factories/docs-sync/docs-sync.json"),
        Some("24h"),
        None,
        "7793790bc3900d848bca985c26477c05fccf45acaf3c8f0e12322104009be36d",
    ),
];

/// Verifies that raw starter factory JSON bytes match the pinned SHA-256 signature and hermetic invariants.
pub fn verify_signature(name: &str, raw_bytes: &[u8]) -> Result<String, String> {
    let entry = STARTER_FACTORIES
        .iter()
        .find(|(n, ..)| *n == name.trim())
        .ok_or_else(|| format!("unknown signed starter factory {}", name))?;
    let expected = entry.6;
    let actual = crate::brief::sha256_hex(raw_bytes);
    if actual != expected {
        return Err(format!(
            "starter factory {} failed SHA-256 signature verification (expected {}, got {})",
            name, expected, actual
        ));
    }
    let val: Value = serde_json::from_slice(raw_bytes)
        .map_err(|e| format!("starter factory {} has invalid JSON: {}", name, e))?;
    if val["workers"]
        .as_array()
        .map(|w| w.iter().any(|p| p["role"].as_str() == Some("human")))
        .unwrap_or(true)
    {
        return Err(format!("starter factory {} must define non-human workers", name));
    }
    if val["validator"].is_null() {
        return Err(format!("starter factory {} must declare a validator", name));
    }
    Ok(actual)
}

/// Verifies the embedded bytes and structure of a signed starter factory (`fail-closed`).
pub fn verify_builtin(name: &str) -> Result<String, String> {
    let entry = STARTER_FACTORIES
        .iter()
        .find(|(n, ..)| *n == name.trim())
        .ok_or_else(|| format!("no signed starter factory {}", name))?;
    verify_signature(name, entry.3.as_bytes())
}

fn starter_profile(name: &str) -> Result<Value, String> {
    let entry = STARTER_FACTORIES
        .iter()
        .find(|(n, ..)| *n == name.trim())
        .ok_or_else(|| format!("no starter factory {}", name))?;
    let sha = verify_signature(name, entry.3.as_bytes())?;
    let mut val: Value = serde_json::from_str(entry.3)
        .map_err(|e| format!("starter factory {} JSON parse failed: {}", name, e))?;
    if let Some(obj) = val.as_object_mut() {
        if obj.get("every").is_none() && obj.get("at").is_none() && obj.get("cron").is_none() {
            if let Some(every) = entry.4 {
                obj.insert("every".to_string(), json!(every));
            } else if let Some(at) = entry.5 {
                obj.insert("at".to_string(), json!(at));
            }
        }
        obj.insert("signature_sha256".to_string(), json!(sha));
    }
    Ok(val)
}

const NOTE: &str = "Ignore the .penelope folder: it holds the run files of Penelope itself.";

fn judge(task: &str) -> Value {
    json!({"name": "verifier", "role": "judge", "model": "judge", "task": task})
}

fn mail_check() -> Value {
    json!({
        "name": "mail-check", "purpose": "Read the inbox and list what is new, with sender and subject. Nothing is sent or deleted.",
        "every": "1h",
        "workers": [{"name": "reader", "role": "scout", "model": "weak",
                     "task": "Read the new mail with the mail tools of this project. List each new message as sender, subject and one line. Do not reply, send, move or delete anything. If no mail tool is set up, say so in one line."}],
        "validator": judge("Check that the list names real messages from the tool output, or says that no mail tool exists. Nothing may have been sent."),
        "max_models": 2, "max_steps": 4, "retries": 0, "worktree": false
    })
}

fn repo_check() -> Value {
    json!({
        "name": "repo-check", "purpose": "Read-only summary of the repository: git status, the last 5 commits, open TODOs.",
        "every": "1d",
        "workers": [{"name": "inspector", "role": "scout", "model": "weak",
                     "task": format!("Run `git status --porcelain` once and `git log -5 --oneline`. Summarize dirty files, the last commits and TODO or FIXME lines in changed files. Count entries from the one command output, not from memory. {} Do not change any file.", NOTE)}],
        "validator": judge("Check that the summary matches the git output the inspector produced, and that no file was changed."),
        "max_models": 2, "max_steps": 4, "retries": 0, "worktree": false
    })
}

fn daily_report() -> Value {
    json!({
        "name": "daily-report", "purpose": "One short report per day: what changed in the repository and which factories ran, with their result lines.",
        "at": "18:00",
        "workers": [{"name": "reporter", "role": "scout", "model": "weak",
                     "task": format!("Collect the work of the last 24 hours: `git log --since=\"24 hours ago\" --oneline` and the factory lines of .penelope/inbox.jsonl (kinds factory_done and factory_failed). Write at most 8 lines: what changed, what ran, what failed. {} Do not change any file.", NOTE)}],
        "validator": judge("Check that every line of the report comes from the git log or the inbox lines the reporter read."),
        "max_models": 2, "max_steps": 4, "retries": 0, "worktree": false
    })
}

pub fn all() -> Vec<Template> {
    let mut list = vec![
        Template { name: "mail-check", summary: "reads new mail, lists sender and subject, sends nothing", schedule: "every 1h", signed: false, profile: mail_check },
        Template { name: "repo-check", summary: "git status and the last commits, read-only", schedule: "every 1d", signed: false, profile: repo_check },
        Template { name: "daily-report", summary: "one report of the day: commits and factory results", schedule: "daily at 18:00", signed: false, profile: daily_report },
    ];
    for &(name, summary, schedule, ..) in STARTER_FACTORIES {
        // Starter profiles are parsed directly via starter_profile(name) in profile_value().
        list.push(Template { name, summary, schedule, signed: true, profile: repo_check });
    }
    list
}

pub fn get(name: &str) -> Option<Template> {
    all().into_iter().find(|t| t.name == name.trim())
}

/// The profile JSON of a template or signed starter factory, ready for `clusters::parse_profile`.
pub fn profile_value(name: &str) -> Result<Value, String> {
    let t = get(name).ok_or_else(|| format!("no template {}. `penelope factory templates` lists them.", name))?;
    if t.signed {
        return starter_profile(t.name);
    }
    Ok((t.profile)())
}

pub fn list_text() -> String {
    let mut out = String::from("Factory templates & signed starter factories (penelope factory new NAME --template T)\n\n");
    for t in all() {
        let tag = if t.signed { " [signed]" } else { "" };
        out.push_str(&format!("  {:<20} {} · {}{}\n", t.name, t.summary, t.schedule, tag));
    }
    out.push_str("\nA template makes the profile for you; --every, --at or --cron replace its schedule and --goal its purpose.\n\
                  Example: penelope factory new repo-health --template repo-health-check --yes\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_template_is_a_valid_profile_without_a_human_part_and_with_a_schedule() {
        for t in all() {
            let p = crate::clusters::parse_profile(&profile_value(t.name).unwrap(), t.name).unwrap();
            assert!(p.workers.iter().all(|w| w.role != "human"), "{}", t.name);
            assert!(p.every.is_some() || p.at.is_some(), "{} has no schedule", t.name);
            assert!(p.purpose.is_some());
            if t.signed {
                assert!(verify_builtin(t.name).is_ok(), "signed starter {} failed", t.name);
            }
        }
        assert!(get("nope").is_none() && profile_value("nope").is_err());
    }

    #[test]
    fn starter_factory_signature_rejects_tampered_bytes() {
        assert_eq!(STARTER_FACTORIES.len(), 6);
        let raw = STARTER_FACTORIES[0].3.as_bytes();
        assert!(verify_signature(STARTER_FACTORIES[0].0, raw).is_ok());
        let mut tampered = raw.to_vec();
        tampered[0] = b' ';
        assert!(verify_signature(STARTER_FACTORIES[0].0, &tampered).unwrap_err().contains("SHA-256"));
    }
}
