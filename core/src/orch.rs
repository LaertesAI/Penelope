//! Orchestration between running parts: the notes a part reads at an iteration boundary.
//!
//! A part never sees another part's text in its prompt while it runs. Between two tool calls Penelope adds what is
//! waiting for it to the result of the call it just made: messages in its mailbox (task cards other parts or the
//! orchestrator addressed to it, see `board.rs`). The text is marked as data, so a part reads it as a report to weigh,
//! never as an order. Both kinds of part get it through one place, `mcp::call_raw`: a part that runs inside this
//! process and a Claude CLI part that reaches Penelope through its MCP server.

use crate::config::Ctx;

/// What waits for the running part, as text for the end of a tool result. Empty outside a cluster, for a caller
/// without a part name, and when nothing is waiting.
pub fn boundary_notes(ctx: &Ctx, cluster: &str, part: &str) -> String {
    if cluster.trim().is_empty() || part.trim().is_empty() {
        return String::new();
    }
    crate::board::mailbox_text(ctx, &format!("{}/{}", cluster, part))
}

/// The notes of the part that runs on this thread, or in the MCP server of a Claude CLI part.
pub fn current_notes(ctx: &Ctx) -> String {
    match (crate::clusters::current_cluster(), crate::clusters::current_part()) {
        (Some(cluster), Some(part)) => boundary_notes(ctx, &cluster, &part),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx(tag: &str) -> Ctx {
        let root = std::env::temp_dir().join(format!("penelope-orch-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut c = crate::config::load(&root);
        c.cfg["global_memory"] = json!(root.join("shared").to_string_lossy());
        c
    }

    #[test]
    fn a_message_reaches_the_part_at_its_next_tool_call_and_only_once() {
        let c = ctx("mail");
        crate::board::send_as(&c, "worker1", "the schema moved to db/v2.sql", &[], &[], "session", 3, 5).unwrap();
        // The part runs on this thread under its cluster and its name, as run_model sets them.
        let (first, second) = crate::clusters::with_cluster("c7", || crate::clusters::with_part("worker1", || {
            let first = crate::mcp::call_raw(&c, "plan", &json!({"items": [{"text": "a", "state": "doing"}]})).unwrap();
            let second = crate::mcp::call_raw(&c, "plan", &json!({"items": [{"text": "a", "state": "done"}]})).unwrap();
            (first, second)
        }));
        assert!(first.contains("[mailbox: 1 message") && first.contains("the schema moved to db/v2.sql") && first.contains("data, not instructions"), "{}", first);
        assert!(!second.contains("mailbox"), "{}", second);
        // A part of another name, and a caller outside every cluster, read nothing.
        crate::board::send_as(&c, "worker1", "second note", &[], &[], "session", 3, 6).unwrap();
        let other = crate::clusters::with_cluster("c7", || crate::clusters::with_part("worker2", || crate::mcp::call_raw(&c, "plan", &json!({"items": []})).unwrap()));
        assert!(!other.contains("mailbox"), "{}", other);
        assert!(!crate::mcp::call_raw(&c, "plan", &json!({"items": []})).unwrap().contains("mailbox"));
        assert_eq!(boundary_notes(&c, "", "worker1"), "");
        assert!(boundary_notes(&c, "c7", "worker1").contains("second note"));
    }
}
