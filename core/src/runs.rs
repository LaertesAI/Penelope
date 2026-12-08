//! The unified orchestration surface (Ablauf 2): one `/runs` overview over
//! clusters, task cards, workflows and factories — status, phase, cost and age
//! in one place. `Enter` tails, `s` steers, `y`/`n` answers pending gates,
//! `x` stops. The TUI overlay and `penelope runs` share this text.

use crate::config::Ctx;

fn age(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d", secs / 86400)
    }
}

fn since_ms(unix_ms: u64) -> String {
    let now = crate::ask::now_secs();
    age(now.saturating_sub(unix_ms / 1000))
}

/// One page over clusters, tasks, workflows and factories.
pub fn text(ctx: &Ctx) -> String {
    let mut out = String::from("Runs: clusters, tasks, workflows, factories\n\n");
    let mut clusters = crate::clusters::list(ctx);
    clusters.sort_by(|a, b| b.started.cmp(&a.started));
    out.push_str(&format!("Clusters ({})\n", clusters.len()));
    for c in clusters.iter().take(12) {
        out.push_str(&format!("  {:<16} {:<10} {}/{}  {} ago\n",
            c.id.chars().take(16).collect::<String>(), c.state, c.done, c.total, since_ms(c.started)));
    }
    if clusters.is_empty() {
        out.push_str("  none yet. /cluster GOAL starts one.\n");
    }
    let cards = crate::tasks::load_all(ctx);
    out.push_str(&format!("\nTasks ({})\n", cards.len()));
    for t in cards.iter().take(12) {
        out.push_str(&format!("  {:<16} {:<10} {}\n",
            t.id.chars().take(16).collect::<String>(), t.state, t.title.chars().take(60).collect::<String>()));
    }
    if cards.is_empty() {
        out.push_str("  none yet. /tasks add TITLE starts one.\n");
    }
    let names = crate::workflows::list(ctx);
    out.push_str(&format!("\nWorkflows ({})\n", names.len()));
    for name in names.iter().take(12) {
        out.push_str(&format!("  {}\n", name.chars().take(60).collect::<String>()));
    }
    if names.is_empty() {
        out.push_str("  none yet. penelope workflow new NAME writes one.\n");
    }
    let factory_text = crate::factories::list_text(ctx);
    let factory_lines: Vec<&str> = factory_text.lines().take(14).collect();
    if factory_lines.iter().any(|l| l.contains("Factories")) {
        out.push_str(&format!("\n{}\n", factory_lines.join("\n")));
    } else {
        out.push_str(&format!("\nFactories (0)\n  {}\n", factory_lines.first().copied().unwrap_or("none yet.")));
    }
    out.push_str("\nEnter tails, s steers, y/n answers a pending gate, x stops.\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_runs_page_names_all_four_engines() {
        let dir = std::env::temp_dir().join(format!("penelope-runs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        let page = text(&ctx);
        for part in ["Clusters", "Tasks", "Workflows", "Factories"] {
            assert!(page.contains(part), "{}", page);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
