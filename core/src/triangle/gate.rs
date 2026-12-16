//! Hard Module Integration Gate (`run_module_gate`), Layer 4b AST Attribute-Mutator Tracer,
//! and atomic per-DAG-node Git checkpoints (`git_checkpoint`) executed via `Nostos`.

use crate::triangle::ast_patch::validate_syntax_file;
use crate::triangle::repair::execute_python_test;
use crate::triangle::slots::{ModuleSkeleton, SlotSpec};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleGateResult {
    pub passed: bool,
    pub compiler_ok: bool,
    pub output: String,
    pub duration_ms: u64,
}

/// Runs compiler check (`py_compile`) + module integration test after all slots in a module pass.
pub fn run_module_gate(work_root: &Path, skeleton: &ModuleSkeleton) -> ModuleGateResult {
    let started = Instant::now();
    let abs = work_root.join(&skeleton.file_path);
    if let Err(err) = validate_syntax_file(&abs) {
        return ModuleGateResult {
            passed: false,
            compiler_ok: false,
            output: err,
            duration_ms: started.elapsed().as_millis() as u64,
        };
    }
    let test_res = execute_python_test(work_root, &skeleton.file_path, &skeleton.module_integration_test);
    ModuleGateResult {
        passed: test_res.passed,
        compiler_ok: true,
        output: test_res.output,
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

/// Extracts `self.<attr>` names and `AttributeError` field names from a failing traceback.
pub fn extract_traceback_attributes(traceback: &str) -> Vec<String> {
    let mut attrs = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(re_self) = Regex::new(r"self\.([A-Za-z_][A-Za-z0-9_]*)") {
        for cap in re_self.captures_iter(traceback) {
            if let Some(m) = cap.get(1) {
                let s = m.as_str().to_string();
                if seen.insert(s.clone()) {
                    attrs.push(s);
                }
            }
        }
    }
    if let Ok(re_attr_err) = Regex::new(r"has no attribute '([A-Za-z_][A-Za-z0-9_]*)'") {
        for cap in re_attr_err.captures_iter(traceback) {
            if let Some(m) = cap.get(1) {
                let s = m.as_str().to_string();
                if seen.insert(s.clone()) {
                    attrs.push(s);
                }
            }
        }
    }
    attrs
}

/// Layer 4b AST Attribute-Mutator Tracer: finds all slots/methods in `source` whose AST mutates
/// any `self.<attr>` in `attrs`, prioritizing non-`__init__` mutators so only the guilty slot is
/// escalated instead of blaming the innocent consumer method.
pub fn trace_attribute_mutator_slots(
    source: &str,
    traceback: &str,
    slots: &[SlotSpec],
) -> Vec<String> {
    let attrs = extract_traceback_attributes(traceback);
    if attrs.is_empty() || slots.is_empty() {
        return Vec::new();
    }

    let mut method_hits = find_python_ast_mutators(source, &attrs);
    if method_hits.is_empty() {
        method_hits = find_line_mutators_fallback(source, &attrs);
    }

    // Prioritize non-`__init__` mutators before `__init__` so invariant-breaking overwrites win.
    method_hits.sort_by_key(|(_, func)| if func == "__init__" { 1usize } else { 0usize });

    let mut resolved_slots = Vec::new();
    for (cls_opt, func_name) in method_hits {
        if let Some(slot) = slots.iter().find(|s| {
            s.func_name == func_name
                && match (&cls_opt, &s.class_name) {
                    (Some(a), Some(b)) => a == b,
                    (None, None) => true,
                    (Some(_), None) | (None, Some(_)) => true,
                }
        }) {
            if !resolved_slots.contains(&slot.slot_id) {
                resolved_slots.push(slot.slot_id.clone());
            }
        }
    }
    // If AttributeError reports a missing `self.<attr>` and NO slot assigns it yet, blame `__init__`.
    if resolved_slots.is_empty() && traceback.contains("has no attribute") {
        if let Some(init_slot) = slots.iter().find(|s| s.func_name == "__init__") {
            resolved_slots.push(init_slot.slot_id.clone());
        }
    }
    resolved_slots
}

fn find_python_ast_mutators(source: &str, attrs: &[String]) -> Vec<(Option<String>, String)> {
    let py = r#"
import ast, json, sys
payload = json.loads(sys.stdin.read())
src = payload["source"]
targets = set(payload["attrs"])
tree = ast.parse(src)
hits = []

def scan_fn(cls_name, fn_node):
    for node in ast.walk(fn_node):
        assigned = []
        if isinstance(node, ast.Assign):
            assigned = node.targets
        elif isinstance(node, (ast.AugAssign, ast.AnnAssign)):
            assigned = [node.target]
        for t in assigned:
            if isinstance(t, ast.Attribute) and isinstance(t.value, ast.Name) and t.value.id == "self" and t.attr in targets:
                hits.append([cls_name, fn_node.name])
                return

for top in tree.body:
    if isinstance(top, ast.ClassDef):
        for item in top.body:
            if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                scan_fn(top.name, item)
    elif isinstance(top, (ast.FunctionDef, ast.AsyncFunctionDef)):
        scan_fn(None, top)

print(json.dumps(hits))
"#;
    let payload = serde_json::json!({ "source": source, "attrs": attrs }).to_string();
    let Ok(mut child) = Command::new("python3")
        .args(["-B", "-c", py])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(payload.as_bytes());
    }
    let Ok(out) = child.wait_with_output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let Ok(rows) = serde_json::from_slice::<Vec<(Option<String>, String)>>(&out.stdout) else {
        return Vec::new();
    };
    rows
}

fn find_line_mutators_fallback(source: &str, attrs: &[String]) -> Vec<(Option<String>, String)> {
    let mut hits = Vec::new();
    let mut current_class: Option<String> = None;
    let mut current_fn: Option<String> = None;
    for line in source.lines() {
        let indent = line.len().saturating_sub(line.trim_start().len());
        let t = line.trim_start();
        if indent == 0 && t.starts_with("class ") {
            current_class = t["class ".len()..]
                .split(['(', ':'])
                .next()
                .map(|s| s.trim().to_string());
            current_fn = None;
            continue;
        }
        if let Some(rest) = t.strip_prefix("async def ").or_else(|| t.strip_prefix("def ")) {
            current_fn = rest.split('(').next().map(|s| s.trim().to_string());
            continue;
        }
        if let Some(ref fn_name) = current_fn {
            for attr in attrs {
                let needle = format!("self.{attr}");
                if t.contains(&needle) && t.contains('=') && !t.contains("==") {
                    let entry = (current_class.clone(), fn_name.clone());
                    if !hits.contains(&entry) {
                        hits.push(entry);
                    }
                }
            }
        }
    }
    hits
}

/// Creates a real Git checkpoint commit after a module passes 100% of its Hard Module Gate.
/// Returns `Ok(None)` when `work_root` is not inside a Git worktree or nothing changed.
pub fn git_checkpoint(
    work_root: &Path,
    node_id: &str,
    rel_path: &str,
    contract_hash: &str,
) -> Result<Option<String>, String> {
    let is_git = Command::new("git")
        .args(["-C", &work_root.to_string_lossy(), "rev-parse", "--is-inside-work-tree"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    match is_git {
        Ok(o) if o.status.success() => {}
        _ => return Ok(None),
    }

    let add = Command::new("git")
        .args(["-C", &work_root.to_string_lossy(), "add", "--", rel_path])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git add checkpoint: {e}"))?;
    if !add.status.success() {
        return Err(String::from_utf8_lossy(&add.stderr).trim().to_string());
    }

    let diff_cached = Command::new("git")
        .args(["-C", &work_root.to_string_lossy(), "diff", "--cached", "--quiet", "--", rel_path])
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("git diff --cached: {e}"))?;
    if diff_cached.success() {
        return Ok(None);
    }

    let short_hash = &contract_hash[..12.min(contract_hash.len())];
    let msg = format!("ltp-v2 checkpoint({node_id}): {rel_path} [contract:{short_hash}]");
    let commit = Command::new("git")
        .args([
            "-C",
            &work_root.to_string_lossy(),
            "-c",
            "user.name=Penelope LTP",
            "-c",
            "user.email=penelope@laertes.local",
            "commit",
            "-m",
            &msg,
            "--",
            rel_path,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git commit checkpoint: {e}"))?;
    if !commit.status.success() {
        return Err(String::from_utf8_lossy(&commit.stderr).trim().to_string());
    }

    let rev = Command::new("git")
        .args(["-C", &work_root.to_string_lossy(), "rev-parse", "--short", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "HEAD".into());
    Ok(Some(rev))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ast_attribute_mutator_traces_cross_method_state_bug_and_identifies_only_guilty_slot() {
        // Classic cross-method invariant bug:
        // `__init__` creates `self._stop = threading.Event()`,
        // `cancel()` mistakenly overwrites `self._stop = False`,
        // `is_stopped()` crashes at runtime with `AttributeError: 'bool' object has no attribute 'is_set'`.
        let buggy_source = r#"import threading

class Worker:
    def __init__(self):
        self._stop = threading.Event()

    def cancel(self):
        self._stop = False

    def is_stopped(self) -> bool:
        return self._stop.is_set()
"#;
        let slots = vec![
            SlotSpec {
                slot_id: "worker.py::Worker.__init__".into(),
                file_path: "worker.py".into(),
                class_name: Some("Worker".into()),
                func_name: "__init__".into(),
                signature: "def __init__(self):".into(),
                indent: "    ".into(),
                description: "init event".into(),
                unit_test_code: "".into(),
            },
            SlotSpec {
                slot_id: "worker.py::Worker.cancel".into(),
                file_path: "worker.py".into(),
                class_name: Some("Worker".into()),
                func_name: "cancel".into(),
                signature: "def cancel(self):".into(),
                indent: "    ".into(),
                description: "set event".into(),
                unit_test_code: "".into(),
            },
            SlotSpec {
                slot_id: "worker.py::Worker.is_stopped".into(),
                file_path: "worker.py".into(),
                class_name: Some("Worker".into()),
                func_name: "is_stopped".into(),
                signature: "def is_stopped(self) -> bool:".into(),
                indent: "    ".into(),
                description: "check event".into(),
                unit_test_code: "".into(),
            },
        ];

        let traceback = r#"Traceback (most recent call last):
  File "worker.py", line 11, in is_stopped
    return self._stop.is_set()
AttributeError: 'bool' object has no attribute 'is_set'"#;

        let guilty = trace_attribute_mutator_slots(buggy_source, traceback, &slots);
        assert!(!guilty.is_empty(), "tracer must identify offending mutator slot");
        assert_eq!(
            guilty[0], "worker.py::Worker.cancel",
            "tracer must blame `cancel` (non-__init__ mutator), not `is_stopped`: {guilty:?}"
        );
        assert!(!guilty.contains(&"worker.py::Worker.is_stopped".to_string()));
    }
}
