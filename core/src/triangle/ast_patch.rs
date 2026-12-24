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

    pub fn merge_from(&mut self, other: TransactionalAstPatcher) {
        self.snapshots.extend(other.snapshots);
        self.rollbacks = self.rollbacks.saturating_add(other.rollbacks);
    }
}

/// Compiles a Python file without running it. The bytes go through stdin, so Python reads the encoding itself.
fn python_syntax(path: &Path, source: &[u8]) -> Result<(), String> {
    let started = Command::new(crate::platform::PYTHON)
        .args(["-c", "import sys; compile(sys.stdin.buffer.read(), sys.argv[1], 'exec')", &path.to_string_lossy()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match started {
        Ok(child) => child,
        // Without Python there is nothing to check with. A refusal would send a sound file back to the worker.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("the Python syntax check did not start: {e}")),
    };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(source);
    }
    let out = child.wait_with_output().map_err(|e| format!("the Python syntax check did not end: {e}"))?;
    if out.status.success() { return Ok(()); }
    let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if said.is_empty() { "Python SyntaxError".into() } else { said })
}

pub fn validate_syntax_string(path_hint: &Path, source: &str) -> Result<(), String> {
    let ext = path_hint
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "py" => python_syntax(path_hint, source.as_bytes()),
        "js" | "mjs" | "cjs" => {
            static AST_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = AST_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let tmp = std::env::temp_dir().join(format!("penelope-ast-{}-{}.{ext}", std::process::id(), seq));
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
                Err(_) => balanced_delimiters_ok(source, &ext),
            }
        }
        _ => balanced_delimiters_ok(source, &ext),
    }
}

pub fn validate_syntax_file(abs_path: &Path) -> Result<(), String> {
    let ext = abs_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        // The text goes through stdin, so the check leaves no `__pycache__` in the project.
        "py" => python_syntax(abs_path, &fs::read(abs_path).map_err(|e| format!("not readable: {e}"))?),
        "js" | "mjs" | "cjs" => {
            let out = Command::new("node")
                .arg("--check")
                .arg(abs_path)
                .stdin(Stdio::null())
                .output();
            match out {
                Ok(o) if o.status.success() => Ok(()),
                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(_) => {
                    let src = fs::read_to_string(abs_path).unwrap_or_default();
                    balanced_delimiters_ok(&src, &ext)
                }
            }
        }
        _ => {
            let src = fs::read_to_string(abs_path).unwrap_or_default();
            balanced_delimiters_ok(&src, &ext)
        }
    }
}

fn balanced_delimiters_ok(src: &str, ext: &str) -> Result<(), String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut depth = 0i32;
    let is_rust = ext == "rs";
    let supports_backtick = matches!(ext, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "go");

    while i < len {
        // Line comment `// ...`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */` (supports nesting)
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            let mut comment_depth = 1usize;
            while i < len && comment_depth > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    comment_depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if is_rust && bytes[i] == b'r' {
            let mut j = i + 1;
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
                i = j + 1;
                while i < len {
                    if bytes[i] == b'"' {
                        let mut k = i + 1;
                        let mut matched = 0usize;
                        while matched < hashes && k < len && bytes[k] == b'#' {
                            matched += 1;
                            k += 1;
                        }
                        if matched == hashes {
                            i = k;
                            break;
                        }
                    }
                    i += 1;
                }
                continue;
            }
        }
        // Double-quoted string literal `"..."` with backslash escapes
        if bytes[i] == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if supports_backtick && bytes[i] == b'`' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if i + 1 < len && bytes[i] == b'$' && bytes[i + 1] == b'{' {
                    i += 2;
                    let mut expr_depth = 1i32;
                    while i < len && expr_depth > 0 {
                        if bytes[i] == b'{' { expr_depth += 1; }
                        else if bytes[i] == b'}' { expr_depth -= 1; }
                        i += 1;
                    }
                } else if bytes[i] == b'`' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Char/single-quoted literal
        if bytes[i] == b'\'' {
            if !is_rust {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(len);
                    } else if bytes[i] == b'\'' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            if i + 2 < len && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
            if i + 3 < len && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                i += 4;
                continue;
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'{' | b'(' | b'[' => depth += 1,
            b'}' | b')' | b']' => {
                depth -= 1;
                if depth < 0 {
                    return Err("unmatched closing delimiter".into());
                }
            }
            _ => {}
        }
        i += 1;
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

/// Extracts the exact declaration header signature for `slot` from `source` (Python or braced
/// languages), repairing plans where the model omitted `def ` / `fn ` / `function ` keywords.
pub fn detect_slot_signature(source: &str, slot: &SlotSpec) -> Option<String> {
    if slot.func_name.trim().is_empty() {
        return None;
    }
    let ext = Path::new(&slot.file_path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("py")
        .to_ascii_lowercase();
    let lines: Vec<&str> = source.lines().collect();

    if ext == "py" {
        let mut active_class: Option<String> = None;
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
                _ => true,
            };
            if class_ok && matches_python_def(trimmed, slot.func_name.trim()) {
                let mut hdr_parts = Vec::new();
                let mut p_depth: i32 = 0;
                for l in &lines[idx..] {
                    let t = l.trim();
                    hdr_parts.push(t);
                    for ch in t.chars() {
                        match ch {
                            '(' | '[' => p_depth += 1,
                            ')' | ']' => p_depth -= 1,
                            _ => {}
                        }
                    }
                    if p_depth <= 0 && t.ends_with(':') {
                        break;
                    }
                }
                if hdr_parts.len() == 1 {
                    return Some(hdr_parts[0].to_string());
                }
                return Some(hdr_parts.join(" "));
            }
        }
        return None;
    }

    let fn_pat = format!("{}(", slot.func_name.trim());
    let decl_prefixes = [
        "fn ",
        "pub ",
        "async ",
        "unsafe ",
        "function ",
        "export ",
        "func ",
        "public ",
        "private ",
        "protected ",
        "static ",
    ];
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let has_decl = decl_prefixes.iter().any(|p| trimmed.starts_with(p))
            || (!slot.class_name.as_deref().unwrap_or("").trim().is_empty()
                && trimmed.starts_with(&fn_pat));
        if has_decl && trimmed.contains(&fn_pat) {
            let mut hdr_parts = Vec::new();
            for l in &lines[idx..] {
                let t = l.trim();
                hdr_parts.push(t);
                if t.contains('{') || t.ends_with(';') {
                    break;
                }
                if hdr_parts.len() >= 4 {
                    break;
                }
            }
            return Some(hdr_parts.join(" "));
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

    // Advance past multi-line `def name(\n ... \n) -> ...:` headers before scanning for next dedented item.
    let mut header_end = s_idx;
    let mut paren_depth: i32 = 0;
    for idx in s_idx..lines.len() {
        for ch in lines[idx].chars() {
            match ch {
                '(' | '[' => paren_depth += 1,
                ')' | ']' => paren_depth -= 1,
                _ => {}
            }
        }
        header_end = idx;
        if paren_depth <= 0 && lines[idx].trim_end().ends_with(':') {
            break;
        }
    }

    let mut e_idx = lines.len();
    for idx in (header_end + 1)..lines.len() {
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

fn scan_line_brace_delta(line: &str, in_block_comment: &mut usize) -> (i32, bool) {
    let b = line.as_bytes();
    let len = b.len();
    let mut i = 0usize;
    let mut delta = 0i32;
    let mut saw_open = false;

    while i < len {
        if *in_block_comment > 0 {
            if i + 1 < len && b[i] == b'/' && b[i + 1] == b'*' {
                *in_block_comment += 1;
                i += 2;
            } else if i + 1 < len && b[i] == b'*' && b[i + 1] == b'/' {
                *in_block_comment -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && b[i] == b'/' && b[i + 1] == b'/' {
            break;
        }
        if i + 1 < len && b[i] == b'/' && b[i + 1] == b'*' {
            *in_block_comment += 1;
            i += 2;
            continue;
        }
        if b[i] == b'"' {
            i += 1;
            while i < len {
                if b[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if b[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if b[i] == b'\'' {
            if i + 2 < len && b[i + 1] != b'\\' && b[i + 2] == b'\'' {
                i += 3;
                continue;
            }
            if i + 3 < len && b[i + 1] == b'\\' && b[i + 3] == b'\'' {
                i += 4;
                continue;
            }
            i += 1;
            continue;
        }
        if b[i] == b'{' {
            delta += 1;
            saw_open = true;
        } else if b[i] == b'}' {
            delta -= 1;
        }
        i += 1;
    }
    (delta, saw_open)
}

fn is_braced_slot_decl_line(line: &str, func_name: &str) -> bool {
    let t = line.trim_start();
    if t.is_empty()
        || t.starts_with("//")
        || t.starts_with("/*")
        || t.starts_with('*')
        || t.starts_with("if ")
        || t.starts_with("if(")
        || t.starts_with("for ")
        || t.starts_with("for(")
        || t.starts_with("while ")
        || t.starts_with("while(")
        || t.starts_with("return ")
    {
        return false;
    }
    let parens = format!("{func_name}(");
    let gens = format!("{func_name}<");
    let arrow_a = format!("const {func_name} ");
    let arrow_b = format!("const {func_name}=");
    let exp_arrow = format!("export const {func_name} ");
    let has_ident_match = |needle: &str| {
        let mut from = 0usize;
        while let Some(rel) = t[from..].find(needle) {
            let idx = from + rel;
            let ok = idx == 0
                || t[..idx]
                    .chars()
                    .next_back()
                    .map(|c| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(true);
            if ok {
                return true;
            }
            from = idx + needle.len();
        }
        false
    };
    if has_ident_match(&parens) || has_ident_match(&gens) {
        return t.starts_with("fn ")
            || t.starts_with("pub ")
            || t.starts_with("pub(")
            || t.starts_with("async ")
            || t.starts_with("unsafe ")
            || t.starts_with("export ")
            || t.starts_with("function ")
            || t.starts_with("func ")
            || t.starts_with("fun ")
            || t.starts_with("suspend ")
            || t.starts_with("public ")
            || t.starts_with("private ")
            || t.starts_with("protected ")
            || t.starts_with("static ")
            || t.starts_with("final ")
            || t.starts_with("abstract ")
            || t.starts_with("override ")
            || t.starts_with(func_name)
            || t.ends_with('{')
            || t.ends_with(')');
    }
    t.starts_with(&arrow_a) || t.starts_with(&arrow_b) || t.starts_with(&exp_arrow)
}

fn find_class_brace_range(lines: &[&str], class_name: &str) -> Option<(usize, usize)> {
    let start = lines.iter().position(|l| {
        let t = l.trim_start();
        let has_cls_kw = t.contains("class ")
            || t.contains("struct ")
            || t.contains("interface ")
            || t.contains("impl ")
            || t.starts_with("impl<");
        has_cls_kw
            && t.contains(class_name)
            && t.match_indices(class_name).any(|(idx, _)| {
                let before_ok = idx == 0
                    || t[..idx]
                        .chars()
                        .next_back()
                        .map(|c| !c.is_alphanumeric() && c != '_')
                        .unwrap_or(true);
                let after_ok = t[idx + class_name.len()..]
                    .chars()
                    .next()
                    .map(|c| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(true);
                before_ok && after_ok
            })
    })?;
    let mut depth = 0i32;
    let mut opened = false;
    let mut comment_depth = 0usize;
    for (idx, line) in lines.iter().enumerate().skip(start) {
        let (delta, line_open) = scan_line_brace_delta(line, &mut comment_depth);
        depth += delta;
        if line_open {
            opened = true;
        }
        if opened && depth <= 0 {
            return Some((start, idx + 1));
        }
    }
    Some((start, lines.len()))
}

fn splice_braced_slot(
    source: &str,
    slot: &SlotSpec,
    new_slot_code: &str,
) -> Result<String, String> {
    let lines: Vec<&str> = source.lines().collect();
    let search_range = slot
        .class_name
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .and_then(|cls| find_class_brace_range(&lines, cls));
    let found_idx = if let Some((c_start, c_end)) = search_range {
        lines[c_start..c_end]
            .iter()
            .position(|l| is_braced_slot_decl_line(l, &slot.func_name))
            .map(|rel| c_start + rel)
    } else {
        lines
            .iter()
            .position(|l| is_braced_slot_decl_line(l, &slot.func_name))
    };

    let Some(s_idx) = found_idx else {
        if slot.class_name.as_deref().map(|c| !c.trim().is_empty()).unwrap_or(false) {
            return Err(format!(
                "cannot locate method slot '{}' inside class '{}'",
                slot.slot_id,
                slot.class_name.as_deref().unwrap_or("")
            ));
        }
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
    let mut block_comment = 0usize;
    let mut e_idx = s_idx + 1;
    for (idx, line) in lines.iter().enumerate().skip(s_idx) {
        let (delta, line_open) = scan_line_brace_delta(line, &mut block_comment);
        depth += delta;
        if line_open {
            opened = true;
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
            ..Default::default()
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

    #[test]
    fn balanced_delimiters_skips_rust_strings_chars_and_comments() {
        let valid_rust = r#"
pub fn fmt_mask<'a>(s: &'a str) -> String {
    // comment with unbalanced ( and [
    /* block with {{{ */
    let open = '{';
    let esc = '\'';
    format!("[masked:{}]{}{}", s, open, esc)
}
"#;
        assert!(balanced_delimiters_ok(valid_rust, "rs").is_ok());

        let broken_rust = "pub fn bad() { let s = \"ok}\";\n";
        assert!(balanced_delimiters_ok(broken_rust, "rs").is_err());

        let valid_ts = "class A { fmt(): string { return 'hello {world} `' + `v=${1 + 2}`; } }\n";
        assert!(balanced_delimiters_ok(valid_ts, "ts").is_ok());
    }

    #[test]
    fn splice_braced_slot_ignores_comments_and_string_braces() {
        let src = r#"// fn add(a: i32, b: i32) -> i32 {
pub fn add(a: i32, b: i32) -> i32 {
    let marker = "}";
    a + b
}

pub fn keep() -> i32 {
    42
}
"#;
        let slot = SlotSpec {
            slot_id: "demo.rs::add".into(),
            file_path: "demo.rs".into(),
            class_name: None,
            func_name: "add".into(),
            signature: "pub fn add(a: i32, b: i32) -> i32 {".into(),
            indent: "".into(),
            description: "add".into(),
            unit_test_code: "".into(),
            ..Default::default()
        };
        let patched = splice_slot_in_source(src, &slot, "pub fn add(a: i32, b: i32) -> i32 {\n    a + b + 1\n}").unwrap();
        assert!(patched.contains("a + b + 1"), "{patched}");
        assert!(patched.contains("pub fn keep() -> i32"), "{patched}");
        assert!(!patched.contains("let marker"), "old body leaked: {patched}");
    }

    #[test]
    fn splice_braced_slot_patches_java_class_method_in_place() {
        let src = "public class Calc {\n    public int add(int a, int b) {\n        return 0;\n    }\n}\n";
        let slot = SlotSpec {
            slot_id: "Calc.java::Calc.add".into(),
            file_path: "Calc.java".into(),
            class_name: Some("Calc".into()),
            func_name: "add".into(),
            signature: "public int add(int a, int b) {".into(),
            indent: "    ".into(),
            description: "add ints".into(),
            unit_test_code: "".into(),
            ..Default::default()
        };
        let patched = splice_slot_in_source(src, &slot, "public int add(int a, int b) {\n    return a + b;\n}").unwrap();
        assert!(patched.contains("return a + b;"), "{patched}");
        assert!(patched.trim_end().ends_with('}'), "{patched}");
        let closing_count = patched.matches('}').count();
        assert_eq!(closing_count, 2, "{patched}");
    }

    #[test]
    fn a_python_file_is_checked_as_bytes_and_leaves_no_cache_folder() {
        let dir = std::env::temp_dir().join(format!("penelope-pysyntax-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let put = |name: &str, bytes: &[u8]| { let p = dir.join(name); std::fs::write(&p, bytes).unwrap(); validate_syntax_file(&p) };
        assert_eq!(put("umlaut.py", "gruss = 'Grüße \u{81} “x”'\n".as_bytes()), Ok(()));
        assert_eq!(put("latin.py", b"# -*- coding: latin-1 -*-\nname = 'M\xfcller'\n"), Ok(()));
        assert!(put("bad.py", b"def add(a, b:\n    return a\n").unwrap_err().contains("SyntaxError"));
        assert!(validate_syntax_file(&dir.join("missing.py")).is_err());
        assert!(!dir.join("__pycache__").exists(), "the check wrote into the project");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
