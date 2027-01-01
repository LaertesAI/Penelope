//! Texts that every prompt shares: where a look into code starts, and how an order to a worker is built.
//!
//! One place, so the rules of the lead, the short prompt, the Blobs, the modes and the window never drift apart. All of
//! it is constant: a prompt that holds it stays the same from turn to turn, and the prompt cache keeps working.

macro_rules! graph_first {
    () => { "Code first via the project graph: graph_locate (a symbol) or repo_map, then nostos_fetch for the exact lines; \
grep/find only for text the graph does not index (docs/markdown) or as a last resort." };
}
macro_rules! graph_first_short {
    () => { "Code lookups start at the project graph: graph_locate, then nostos_fetch; grep only as a last resort." };
}
pub(crate) use {graph_first, graph_first_short};

/// The rule in full: `backend::look_rule` (and with it `calibrate::rules_for`), `agentchat::system_prompt`, the scout.
pub const GRAPH_FIRST: &str = graph_first!();
/// One line for a text that stands next to the full rule: `modes::part` and the host text of Penelope Desktop.
pub const GRAPH_FIRST_SHORT: &str = graph_first_short!();

/// The order to a worker in the COSTAR form. Context and objective differ from call to call and stand here; style, tone,
/// audience and response are the same for every call and stand in the system prompt of the worker, where the cache keeps them.
pub fn order(context: &str, objective: &str) -> String {
    let context = context.trim();
    if context.is_empty() { return format!("# OBJECTIVE\n{}\n", objective.trim()); }
    format!("# CONTEXT\n{}\n\n# OBJECTIVE\n{}\n", context, objective.trim())
}

/// What the person asked for, for the context of an order whose objective is `task`. The text of the person stands in an
/// order once: nothing when the task holds the request, and a mark in place of a task that is a piece of the request.
pub fn request_once(request: &str, task: &str) -> String {
    let (request, task) = (request.trim(), task.trim());
    if request.is_empty() || task.contains(request) { return String::new(); }
    // A few words ("fix it") can occur in any request by chance; they cost nothing twice.
    if task.chars().count() >= 40 && request.contains(task) {
        return request.replacen(task, "[here stands your objective, see below]", 1);
    }
    request.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// All prompts of this crate that tell a model how to look into code. The fifth, the host text, has its test in Penelope Desktop.
    #[test]
    fn every_prompt_takes_the_graph_first_rule_from_here_and_says_it_once() {
        let dir = std::env::temp_dir().join(format!("penelope-orient-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        for delegate in ["off", "offer", "auto"] {
            ctx.cfg["delegate"] = json!(delegate);
            assert!(crate::backend::look_rule(&ctx).starts_with(&format!("2. {}", GRAPH_FIRST)), "{}", delegate);
            assert_eq!(crate::backend::rules(&ctx).matches(GRAPH_FIRST).count(), 1);
        }
        ctx.cfg["main"]["prompt"] = json!("short");
        assert_eq!(crate::calibrate::rules_for(&ctx).matches(GRAPH_FIRST).count(), 1);
        let blob = crate::agentchat::system_prompt(&ctx, &crate::agents::Spec { name: "nora".into(), ..Default::default() }, "worker");
        assert_eq!(blob.matches(GRAPH_FIRST).count(), 1, "{}", blob);
        ctx.cfg["_mode"] = json!("code");
        assert!(crate::modes::part("code").contains(GRAPH_FIRST_SHORT));
        // A mode without the tools of the graph must not name them.
        for mode in ["chat", "work", "agents"] { assert!(!crate::modes::part(mode).contains("graph_locate"), "{}", mode); }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_text_of_the_person_stands_in_an_order_once() {
        let request = "Please build the parser for the config file in core/src/parse.rs, and then update the docs.";
        let piece = "build the parser for the config file in core/src/parse.rs";
        for task in [request.to_string(), piece.to_string(), format!("{}\nWrite the test too.", request), "point 2: docs".to_string()] {
            let order = order(&request_once(request, &task), &task);
            assert_eq!(order.matches(piece).count(), 1, "{}", order);
            assert!(order.contains("# OBJECTIVE\n"));
        }
        assert_eq!(request_once("fix it and fix it well", "fix it"), "fix it and fix it well");
        assert_eq!(order("", "x"), "# OBJECTIVE\nx\n");
    }
}
