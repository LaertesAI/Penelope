//! Reproduction test from the person's issue: "schreib direkt in den Harness auch rein, dass nur PRs
//! verwendet werden" and "keine PRs, keine Pushes auf mein" (meaning: never push on my behalf).
//!
//! On the code before the change the harness rules() never spoke about pull requests and never forbade
//! an unasked push, so this test fails there and passes with the rule.

use penelope_core::{backend, config};

fn rules_text() -> String {
    let dir = std::env::temp_dir().join(format!("penelope-pr-only-rule-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let ctx = config::load(&dir);
    let text = backend::rules(&ctx);
    let _ = std::fs::remove_dir_all(&dir);
    text
}

#[test]
fn the_rules_send_git_through_a_pull_request_and_forbid_a_push_nobody_asked_for() {
    let text = rules_text();
    let lower = text.to_lowercase();
    assert!(
        lower.contains("pull request"),
        "the rules never name a pull request, so git work goes straight to the branch: {} bytes",
        text.len()
    );
    assert!(
        lower.contains("no push"),
        "the rules do not forbid a push the person did not ask for: {} bytes",
        text.len()
    );
    assert!(
        lower.contains("unless the person asks"),
        "the rules do not tie a push to the person asking in this turn: {} bytes",
        text.len()
    );
}