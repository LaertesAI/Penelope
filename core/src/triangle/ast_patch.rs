//! Transactional AST slot patcher (`patch_slot`) executed by `Nostos`.
//!
//! Maintains `last_valid_snapshot` per file so that any syntax error during patching immediately
//! rolls the file on disk back to the last parser-verified snapshot and bases subsequent retries
//! cleanly on `last_valid_snapshot`.

use crate::triangle::slots::SlotSpec;
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOutcome {
    Applied { source: String },
    SyntaxError { error: String, rolled_back: bool },
}

#[derive(Debug, Default)]
pub struct TransactionalAstPatcher {
    snapshots: HashMap<PathBuf, String>,
    pub rollbacks: usize,
}

fn safe_abs_path(work_root: &Path, rel_path: &str) -> Result<PathBuf, String> {
    let pb = PathBuf::from(rel_path.trim());
    if rel_path.trim().is_empty() || !pb.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(format!("unsafe relative file path: `{rel_path}`"));
    }
    Ok(work_root.join(pb))
}

impl TransactionalAstPatcher {
    pub fn last_valid_snapshot(&self, work_root: &Path, rel_path: &str) -> Option<&str> {
        safe_abs_path(work_root, rel_path)
            .ok()
            .and_then(|p| self.snapshots.get(&p).map(String::as_str))
    }

    /// Writes and syntax-checks an initial module skeleton, storing its `last_valid_snapshot`.
    pub fn init_file(
        &mut self,
        work_root: &Path,
        rel_path: &str,
        skeleton_code: &str,
    ) -> Result<(), String> {
        let abs = safe_abs_path(work_root, rel_path)?;
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create parent dir: {e}"))?;
        }
        validate_syntax_string(&abs, skeleton_code)?;
        fs::write(&abs, skeleton_code).map_err(|e| format!("write {}: {e}", abs.display()))?;
        self.snapshots.insert(abs, skeleton_code.to_string());
        Ok(())
    }

    /// Transactionally splices `new_slot_code` into `last_valid_snapshot` and verifies syntax.
    /// On syntax error, leaves the file on disk strictly at `last_valid_snapshot` and records a rollback.
    pub fn patch_slot(
        &mut self,
        work_root: &Path,
        rel_path: &str,
        slot: &SlotSpec,
        new_slot_code: &str,
    ) -> Result<PatchOutcome, String> {
        let abs = safe_abs_path(work_root, rel_path)?;
        let baseline = match self.snapshots.get(&abs) {
            Some(s) => s.clone(),
            None => {
                let cur = fs::read_to_string(&abs)
                    .map_err(|e| format!("missing snapshot and unreadable {}: {e}", abs.display()))?;
                validate_syntax_string(&abs, &cur)?;
                self.snapshots.insert(abs.clone(), cur.clone());
                cur
            }
        };

        let candidate = splice_slot_in_source(&baseline, slot, new_slot_code)?;
        if let Err(err) = validate_syntax_string(&abs, &candidate) {
            // Ensure disk file strictly reflects last_valid_snapshot even if anything external touched it
            fs::write(&abs, &baseline).map_err(|e| format!("rollback write {}: {e}", abs.display()))?;
            self.rollbacks += 1;
            return Ok(PatchOutcome::SyntaxError {
                error: err,
                rolled_back: true,
            });
        }

        // Write candidate and run on-disk compiler check (e.g. py_compile) for double certainty
        fs::write(&abs, &candidate).map_err(|e| format!("write {}: {e}", abs.display()))?;
        if let Err(err) = validate_syntax_file(&abs) {
            fs::write(&abs, &baseline).map_err(|e| format!("rollback write {}: {e}", abs.display()))?;
            self.rollbacks += 1;
            return Ok(PatchOutcome::SyntaxError {
                error: err,
                rolled_back: true,
            });
        }

        self.snapshots.insert(abs, candidate.clone());
        Ok(PatchOutcome::Applied { source: candidate })
    }
}

pub fn validate_syntax_string(path_hint: &Path, source: &str) -> Result<(), String> {
    let ext = path_hint
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "py" => {
            let mut child = Command::new("python3")
                .args([
                    "-c",
                    "import ast, sys; src = sys.stdin.read(); ast.parse(src); compile(src, sys.argv[1], 'exec')",
                    &path_hint.to_string_lossy(),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("python3 ast check failed to spawn: {e}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                use std::io::Write;
                let _ = stdin.write_all(source.as_bytes());
            }
            let out = child
                .wait_with_output()
                .map_err(|e| format!("python3 ast wait: {e}"))?;
            if out.status.success() {
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Err(if stderr.is_empty() {
                    "Python SyntaxError".into()
                } else {
                    stderr
                })
            }
        }
        "js" | "mjs" | "cjs" => {
            let tmp = std::env::temp_dir().join(format!("penelope-ast-{}.js", std::process::id()));
            fs::write(&tmp, source).map_err(|e| format!("tmp js write: {e}"))?;
            let out = Command::new("node")
                .arg("--check")
                .arg(&tmp)
                .stdin(Stdio::null())
                .output();
            let _ = fs::remove_file(&tmp);
            match out {
                Ok(o) if o.status.success() => Ok(()),
                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(_) => balanced_delimiters_ok(source),
            }
        }
        _ => balanced_delimiters_ok(source),
    }
}

pub fn validate_syntax_file(abs_path: &Path) -> Result<(), String> {
    let ext = abs_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "py" {
        let out = Command::new("python3")
            .args([
                "-B",
                "-c",
                "import py_compile, sys; py_compile.compile(sys.argv[1], doraise=True)",
                &abs_path.to_string_lossy(),
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("py_compile spawn: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
    }
    Ok(())
}

fn balanced_delimiters_ok(src: &str) -> Result<(), String> {
    let mut depth = 0i32;
    for ch in src.chars() {
        match ch {
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => {
                depth -= 1;
                if depth < 0 {
                    return Err("unmatched closing delimiter".into());
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        Err("unclosed delimiter in patched file".into())
    } else {
        Ok(())
    }
}

/// Replaces the target function or method block inside `source` cleanly, scoped to `slot.class_name`
/// if provided.
pub fn splice_slot_in_source(
    source: &str,
    slot: &SlotSpec,
    new_slot_code: &str,
) -> Result<String, String> {
    let ext = Path::new(&slot.file_path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("py")
        .to_ascii_lowercase();
    if ext == "py" {
        splice_python_slot(source, slot, new_slot_code)
    } else {
        splice_braced_slot(source, slot, new_slot_code)
    }
}

fn matches_python_def(trimmed: &str, func_name: &str) -> bool {
    let rest = trimmed
        .strip_prefix("async def ")
        .or_else(|| trimmed.strip_prefix("def "));
    match rest {
        Some(r) => r
            .strip_prefix(func_name)
            .map(|after| after.starts_with('(') || after.starts_with(' '))
            .unwrap_or(false),
        None => false,
    }
}

/// Detects the exact leading whitespace of `slot` inside `source`, if present.
pub fn detect_slot_indent(source: &str, slot: &SlotSpec) -> Option<String> {
    let mut active_class: Option<String> = None;
    for line in source.lines() {
        let indent = line.len().saturating_sub(line.trim_start().len());
        let trimmed = line.trim_start();
        if indent == 0 && trimmed.starts_with("class ") {
            let name = trimmed["class ".len()..]
                .split(['(', ':'])
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            active_class = Some(name);
            continue;
        }
        if indent == 0 && !trimmed.is_empty() && !trimmed.starts_with('#') && !trimmed.starts_with('@') {
            active_class = None;
        }
        let class_ok = match &slot.class_name {
            Some(target_cls) if !target_cls.trim().is_empty() => {
                active_class.as_deref() == Some(target_cls.trim())
            }
            _ => true,
        };
        if class_ok && matches_python_def(trimmed, &slot.func_name) {
            return Some(" ".repeat(indent));
        }
    }
    None
}

fn reindent_slot_block(block: &str, target_def_indent: usize) -> String {
    let lines: Vec<&str> = block.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return String::new();
    }
    let current_def_indent = lines[0].len().saturating_sub(lines[0].trim_start().len());
    if current_def_indent == target_def_indent {
        return block.trim_end().to_string();
    }
    let prefix = " ".repeat(target_def_indent);
    let mut out = String::new();
    for line in lines {
        let ind = line.len().saturating_sub(line.trim_start().len());
        let rel = ind.saturating_sub(current_def_indent);
        out.push_str(&prefix);
        for _ in 0..rel {
            out.push(' ');
        }
        out.push_str(line.trim_start());
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn splice_python_slot(
    source: &str,
    slot: &SlotSpec,
    new_slot_code: &str,
) -> Result<String, String> {
    let lines: Vec<&str> = source.lines().collect();
    let mut active_class: Option<String> = None;
    let mut start_idx: Option<usize> = None;
    let mut def_indent: usize = 0;

    for (idx, line) in lines.iter().enumerate() {
        let indent = line.len().saturating_sub(line.trim_start().len());
        let trimmed = line.trim_start();
        if indent == 0 && trimmed.starts_with("class ") {
            let name = trimmed["class ".len()..]
                .split(['(', ':'])
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            active_class = Some(name);
            continue;
        }
        if indent == 0 && !trimmed.is_empty() && !trimmed.starts_with('#') && !trimmed.starts_with('@') {
            active_class = None;
        }

        let class_ok = match &slot.class_name {
            Some(target_cls) if !target_cls.trim().is_empty() => {
                active_class.as_deref() == Some(target_cls.trim())
            }
            _ => indent == slot.indent.len(),
        };

        if class_ok && matches_python_def(trimmed, &slot.func_name) {
            start_idx = Some(idx);
            def_indent = indent;
            break;
        }
    }

    let Some(s_idx) = start_idx else {
        // Fallback: append cleanly if not found in skeleton
        let mut appended = source.trim_end().to_string();
        if !appended.is_empty() {
            appended.push_str("\n\n");
        }
        appended.push_str(new_slot_code.trim_end());
        appended.push('\n');
        return Ok(appended);
    };

    let mut e_idx = lines.len();
    for idx in (s_idx + 1)..lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len().saturating_sub(line.trim_start().len());
        if indent <= def_indent && !trimmed.starts_with('#') {
            e_idx = idx;
            break;
        }
    }

    let mut out = String::new();
    for line in &lines[..s_idx] {
        out.push_str(line);
        out.push('\n');
    }
    let aligned_block = reindent_slot_block(new_slot_code, def_indent);
    out.push_str(&aligned_block);
    out.push('\n');
    if e_idx < lines.len() {
        out.push_str(&lines[e_idx..].join("\n"));
        out.push('\n');
    }
    Ok(out)
}

fn splice_braced_slot(
    source: &str,
    slot: &SlotSpec,
    new_slot_code: &str,
) -> Result<String, String> {
    let needle = format!("{}(", slot.func_name);
    let lines: Vec<&str> = source.lines().collect();
    let Some(s_idx) = lines.iter().position(|l| l.contains(&needle) && (l.contains("fn ") || l.contains("function ") || l.contains("def "))) else {
        let mut appended = source.trim_end().to_string();
        if !appended.is_empty() {
            appended.push_str("\n\n");
        }
        appended.push_str(new_slot_code.trim_end());
        appended.push('\n');
        return Ok(appended);
    };

    let def_indent = lines[s_idx].len().saturating_sub(lines[s_idx].trim_start().len());
    let mut depth = 0i32;
    let mut opened = false;
    let mut e_idx = s_idx + 1;
    for (idx, line) in lines.iter().enumerate().skip(s_idx) {
        for ch in line.chars() {
            if ch == '{' {
                depth += 1;
                opened = true;
            } else if ch == '}' {
                depth -= 1;
            }
        }
        e_idx = idx + 1;
        if opened && depth <= 0 {
            break;
        }
    }

    let mut out = String::new();
    for line in &lines[..s_idx] {
        out.push_str(line);
        out.push('\n');
    }
    let aligned_block = reindent_slot_block(new_slot_code, def_indent);
    out.push_str(&aligned_block);
    out.push('\n');
    if e_idx < lines.len() {
        out.push_str(&lines[e_idx..].join("\n"));
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transactional_ast_rollback_preserves_last_valid_snapshot_on_syntax_error() {
        let dir = std::env::temp_dir().join(format!(
            "penelope-ltp-ast-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let skeleton = "def add(a: int, b: int) -> int:\n    pass\n\ndef mul(a: int, b: int) -> int:\n    return a * b\n";
        let slot_add = SlotSpec {
            slot_id: "calc.py::add".into(),
            file_path: "calc.py".into(),
            class_name: None,
            func_name: "add".into(),
            signature: "def add(a: int, b: int) -> int:".into(),
            indent: "".into(),
            description: "add two numbers".into(),
            unit_test_code: "assert add(2, 3) == 5".into(),
        };

        let mut patcher = TransactionalAstPatcher::default();
        patcher.init_file(&dir, "calc.py", skeleton).unwrap();

        // Broken syntax attempt MUST fail, roll back file to skeleton, and not corrupt future patches
        let bad = "def add(a: int, b: int) -> int:\n    return (a + \n";
        let outcome1 = patcher.patch_slot(&dir, "calc.py", &slot_add, bad).unwrap();
        match outcome1 {
            PatchOutcome::SyntaxError { rolled_back, error } => {
                assert!(rolled_back);
                assert!(!error.is_empty());
            }
            PatchOutcome::Applied { .. } => panic!("broken python syntax must not be applied"),
        }
        assert_eq!(patcher.rollbacks, 1);
        assert_eq!(std::fs::read_to_string(dir.join("calc.py")).unwrap(), skeleton);

        // Next valid patch starts cleanly from last_valid_snapshot and preserves `mul`
        let good = "def add(a: int, b: int) -> int:\n    return a + b\n";
        let outcome2 = patcher.patch_slot(&dir, "calc.py", &slot_add, good).unwrap();
        assert!(matches!(outcome2, PatchOutcome::Applied { .. }));
        let disk = std::fs::read_to_string(dir.join("calc.py")).unwrap();
        assert!(disk.contains("return a + b"));
        assert!(disk.contains("return a * b"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
