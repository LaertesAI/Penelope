//! Hand-off from the LTP v2 pipeline to the main model.
//!
//! A module gate runs only the module test that the planner wrote for that module. On the new-build
//! benchmark of 17.12.2026 every pipeline answer that went out on passed gates alone failed the hidden
//! check (0/8): the task's own test files were missing and rules of the task were not met. The main model
//! therefore always gets the pipeline's files with this note and checks them against the whole task.

use super::pipeline::TriangleRunResult;

/// The lines of gate output that go into the note for a failed module.
const GATE_LINES: usize = 6;

/// The note for the main model: which files the pipeline wrote, which gates failed with what output, and
/// the instruction to check the files against every rule of the task and repair them in place.
pub fn handoff_note(res: &TriangleRunResult, workspace: &str) -> String {
    let mut lines = Vec::new();
    if let Some(mods) = res.final_answer["modules"].as_array() {
        for m in mods {
            let path = m["path"].as_str().unwrap_or("?");
            if m["gate_passed"].as_bool().unwrap_or(false) {
                lines.push(format!("- `{path}`: module gate passed"));
            } else {
                let out: Vec<&str> = m["gate_output"]
                    .as_str()
                    .or_else(|| m["output"].as_str())
                    .unwrap_or("")
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .take(GATE_LINES)
                    .collect();
                lines.push(format!("- `{path}`: module gate failed\n  {}", out.join("\n  ")));
            }
        }
    }
    let files = if lines.is_empty() { "- (no module report)".to_string() } else { lines.join("\n") };
    format!(
        "The Triangle pipeline (small worker models) already wrote these files in `{workspace}`:\n{files}\n\n\
         The module gates ran only the pipeline's own module tests. Read each file and check it against every rule \
         of the task above. Write the test files the task asks for, run them and fix what fails. Change a file only \
         where it breaks a rule of the task and keep the parts that work."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn result(modules: serde_json::Value) -> TriangleRunResult {
        TriangleRunResult {
            summary: String::new(),
            final_answer: json!({ "modules": modules }),
            artifacts: Vec::new(),
            metrics: serde_json::from_value(json!({"task_id": "t", "succeeded": true, "escalated": false,
                "cloud_tokens_used": 0, "local_tokens_used": 0, "monolith_baseline_tokens": 0, "saved_tokens": 0,
                "saved_pct": 0.0, "hops": 0, "local_retries": 0, "p50_frame_us": 0.0, "p99_frame_us": 0.0,
                "packet_loss_count": 0, "sisyphus_interventions": 0, "cascade_escalations": 0, "speculate_hits": 0,
                "budget_regime": "Normal"}))
            .unwrap(),
        }
    }

    #[test]
    fn the_note_lists_every_module_and_the_output_of_failed_gates() {
        let res = result(json!([
            {"path": "models.py", "gate_passed": true, "gate_output": ""},
            {"path": "cli.py", "gate_passed": false, "gate_output": "Traceback\n\n  line 3\nNameError: x"},
        ]));
        let note = handoff_note(&res, "/w");
        assert!(note.contains("`/w`"));
        assert!(note.contains("- `models.py`: module gate passed"));
        assert!(note.contains("- `cli.py`: module gate failed\n  Traceback\n    line 3\n  NameError: x"));
        assert!(note.contains("Write the test files the task asks for"));
    }

    #[test]
    fn a_result_without_modules_still_gives_a_note() {
        let note = handoff_note(&result(json!(null)), "/w");
        assert!(note.contains("- (no module report)"));
    }
}
