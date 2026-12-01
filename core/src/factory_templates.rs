//! Built-in factory templates. `penelope factory new NAME --template repo-check` copies one into a profile of the
//! factory, so a first factory needs no profile file. Every template is read-only: its parts look and report, they
//! do not change files or send anything.

use serde_json::{json, Value};

pub struct Template {
    pub name: &'static str,
    pub summary: &'static str,
    /// The schedule the template brings when the command gives none.
    pub schedule: &'static str,
    profile: fn() -> Value,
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
    vec![
        Template { name: "mail-check", summary: "reads new mail, lists sender and subject, sends nothing", schedule: "every 1h", profile: mail_check },
        Template { name: "repo-check", summary: "git status and the last commits, read-only", schedule: "every 1d", profile: repo_check },
        Template { name: "daily-report", summary: "one report of the day: commits and factory results", schedule: "daily at 18:00", profile: daily_report },
    ]
}

pub fn get(name: &str) -> Option<Template> {
    all().into_iter().find(|t| t.name == name.trim())
}

/// The profile JSON of a template, ready for `clusters::parse_profile`.
pub fn profile_value(name: &str) -> Result<Value, String> {
    get(name).map(|t| (t.profile)()).ok_or_else(|| format!("no template {}. `penelope factory templates` lists them.", name))
}

pub fn list_text() -> String {
    let mut out = String::from("Factory templates (penelope factory new NAME --template T)\n\n");
    for t in all() {
        out.push_str(&format!("  {:<13} {} · {}\n", t.name, t.summary, t.schedule));
    }
    out.push_str("\nA template makes the profile for you; --every, --at or --cron replace its schedule and --goal its purpose.\n\
                  Example: penelope factory new repo-health --template repo-check --yes\n");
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
        }
        assert!(get("nope").is_none() && profile_value("nope").is_err());
    }
}
