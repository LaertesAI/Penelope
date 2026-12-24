//! Isolated slot verification (`run_slot_test` via `Nostos` tool runner) and
//! bounded Max-1 local micro-repair (`temperature = 0.35`) on `Telemach`.

use crate::triangle::ast_patch::{validate_syntax_file, PatchOutcome, TransactionalAstPatcher};
use crate::triangle::backend::LtpInferenceBackend;
use crate::triangle::roles::TriangleRole;
use crate::triangle::slots::{
    fill_slot_with_attempt, ModuleSkeleton, SlotFillConfig, SlotSpec, SYSTEM_SLOT_SURGEON,
};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorClass {
    SyntaxIndent,
    Semantic,
    Duplicate,
    Timeout,
    Contract,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Interactive,
    #[default]
    Batch,
}

impl ExecutionMode {
    /// Mode-linked latency weight $\lambda$ (interactive penalizes wall-clock latency more heavily).
    pub fn lambda(self) -> f64 {
        match self {
            Self::Interactive => 0.90,
            Self::Batch => 0.05,
        }
    }
}

/// Classifies a local repair failure into a fault class for Beta-Binomial Bayesian escalation.
pub fn classify_error(err: &str, is_duplicate: bool) -> ErrorClass {
    if is_duplicate {
        return ErrorClass::Duplicate;
    }
    let low = err.to_ascii_lowercase();
    if low.contains("timed out") || low.contains("timeout") {
        return ErrorClass::Timeout;
    }
    if low.contains("syntaxerror")
        || low.contains("indentationerror")
        || low.contains("taberror")
        || low.contains("unexpected indent")
        || low.contains("unindent")
        || low.contains("syntax error")
        || low.contains("expected ':'")
        || low.contains("delimiter")
    {
        return ErrorClass::SyntaxIndent;
    }
    if low.contains("importerror")
        || low.contains("modulenotfounderror")
        || low.contains("contract")
        || low.contains("missing symbol")
        || low.contains("typeerror: ") && low.contains("positional argument")
        || low.contains("schema")
    {
        return ErrorClass::Contract;
    }
    ErrorClass::Semantic
}

/// Closed-form Beta-Binomial Bayesian stopping boundary per error class:
/// continues local repair iff
/// $\hat{p}_{k+1}(\text{err\_class}) > \frac{u_{L,k}}{u_C + (1 - \hat{p}_C) J(k - 1)}$.
/// Returns `(should_continue, p_hat_next, threshold)`.
pub fn bayesian_should_continue_local(
    err_class: ErrorClass,
    failures_k: usize,
    successes_s: usize,
    mode: ExecutionMode,
) -> (bool, f64, f64) {
    let (alpha0, beta0) = match err_class {
        ErrorClass::SyntaxIndent => (4.0_f64, 1.5_f64),
        ErrorClass::Semantic => (2.0_f64, 3.0_f64),
        ErrorClass::Duplicate => (1.0_f64, 4.5_f64),
        ErrorClass::Timeout => (0.4_f64, 5.0_f64),
        ErrorClass::Contract => (0.6_f64, 5.5_f64),
    };
    let k = failures_k.max(1) as f64;
    let s = successes_s as f64;
    let p_hat_next = (alpha0 + s) / (alpha0 + beta0 + s + k);

    let lambda = mode.lambda();
    let u_lk = 0.30 + lambda * 0.60;
    let u_c = 3.20 + lambda * 1.00;
    let p_hat_c = 0.90_f64;
    let j_prev = 1.0 + (failures_k.saturating_sub(1) as f64);
    let threshold = u_lk / (u_c + (1.0 - p_hat_c) * j_prev);
    (p_hat_next > threshold, p_hat_next, threshold)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestExecResult {
    pub passed: bool,
    pub output: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct SlotAttemptTelemetry {
    pub role: TriangleRole,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub latency_ms: u64,
    pub continuations_used: u8,
    pub prompt: String,
    pub code: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SlotLocalOutcome {
    pub passed_locally: bool,
    pub micro_repaired: bool,
    pub last_error: Option<String>,
    pub last_code: Option<String>,
    pub attempts: Vec<SlotAttemptTelemetry>,
}

/// Resolves a project-local Python interpreter (`.venv/bin/python`, `venv/bin/python`, etc.)
/// before falling back to the Python of the system.
pub fn resolve_python_bin(work_root: &Path) -> String {
    let mut cur = Some(work_root.to_path_buf());
    for _ in 0..4 {
        let Some(dir) = cur else { break };
        for rel in [
            ".venv/bin/python",
            ".venv/bin/python3",
            "venv/bin/python",
            "venv/bin/python3",
            ".venv/Scripts/python.exe",
            "venv/Scripts/python.exe",
        ] {
            let cand = dir.join(rel);
            if cand.is_file() {
                return cand.to_string_lossy().to_string();
            }
        }
        cur = dir.parent().map(Path::to_path_buf);
    }
    crate::platform::PYTHON.to_string()
}

fn django_bootstrap_prefix(work_root: &Path) -> String {
    let manage = work_root.join("manage.py");
    let Ok(txt) = std::fs::read_to_string(&manage) else {
        return String::new();
    };
    let needle = "DJANGO_SETTINGS_MODULE";
    let Some(pos) = txt.find(needle) else {
        return String::new();
    };
    let rest = &txt[pos + needle.len()..];
    let first_line = rest.lines().next().unwrap_or("");
    let rhs = first_line
        .split_once('=')
        .or_else(|| first_line.split_once(','))
        .map(|(_, r)| r)
        .unwrap_or(first_line);
    let settings_mod = rhs
        .split(['"', '\''])
        .nth(1)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.')));
    match settings_mod {
        Some(m) => format!(
            "import os\nos.environ.setdefault('DJANGO_SETTINGS_MODULE', '{m}')\ntry:\n    import django\n    django.setup()\nexcept Exception:\n    pass\n"
        ),
        None => String::new(),
    }
}

fn python_module_import_prefix(rel_path: &str) -> String {
    let norm = rel_path.trim().replace('\\', "/");
    let without_ext = norm.strip_suffix(".py").unwrap_or(&norm);
    let mod_name = without_ext
        .trim_end_matches("/__init__")
        .replace('/', ".");
    if mod_name.is_empty() {
        String::new()
    } else {
        format!("from {mod_name} import *\n")
    }
}

fn find_ancestor_file(start: &Path, filename: &str, stop_at: &Path) -> Option<std::path::PathBuf> {
    let mut cur = if start.is_file() { start.parent()?.to_path_buf() } else { start.to_path_buf() };
    loop {
        let cand = cur.join(filename);
        if cand.is_file() {
            return Some(cand);
        }
        if cur == stop_at {
            break;
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

fn is_cargo_offline_dep_error(output: &str) -> bool {
    let low = output.to_ascii_lowercase();
    low.contains("no matching package")
        || low.contains("failed to select a version")
        || low.contains("offline")
        || low.contains("could not connect")
}

fn rustc_only_missing_external_crates(output: &str) -> bool {
    let mut saw_missing_crate_err = false;
    for line in output.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("error[") {
            if trimmed.starts_with("error[E0432]:")
                || trimmed.starts_with("error[E0433]:")
                || trimmed.starts_with("error[E0463]:")
            {
                saw_missing_crate_err = true;
            } else {
                return false;
            }
        } else if trimmed.starts_with("error:") {
            if trimmed.starts_with("error: aborting due to ")
                || trimmed.starts_with("error: could not compile ")
            {
                continue;
            }
            return false;
        }
    }
    saw_missing_crate_err
}

/// Runs syntax/compile verification for non-Python files (Rust `cargo check`, TypeScript `tsc`,
/// JavaScript `node --check`, Java `javac`), never silently returning `passed: true` on broken syntax.
pub fn verify_non_python_module(work_root: &Path, rel_path: &str, test_snippet: &str) -> TestExecResult {
    verify_non_python_module_with_mode(work_root, rel_path, test_snippet, true)
}

/// Same as `verify_non_python_module`, allowing `.rs` verification to stop after `cargo check --offline`
/// (`run_tests = false`) when targeted `cargo test <func_name>` will run next.
pub fn verify_non_python_module_with_mode(
    work_root: &Path,
    rel_path: &str,
    test_snippet: &str,
    run_tests: bool,
) -> TestExecResult {
    let started = Instant::now();
    let abs = work_root.join(rel_path);
    if let Err(err) = validate_syntax_file(&abs) {
        return TestExecResult {
            passed: false,
            output: err,
            duration_ms: started.elapsed().as_millis() as u64,
        };
    }
    let ext = abs
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let ms = || started.elapsed().as_millis() as u64;
    match ext.as_str() {
        "rs" => {
            let mut fell_back_from_offline_cargo = false;
            if let Some(manifest) = find_ancestor_file(&abs, "Cargo.toml", work_root) {
                let manifest_str = manifest.to_string_lossy().to_string();
                match Command::new("cargo")
                    .args(["check", "--offline", "--manifest-path", &manifest_str, "--message-format=short"])
                    .stdin(Stdio::null())
                    .output()
                {
                    Ok(out) => {
                        let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).trim().to_string();
                        if !out.status.success() {
                            if !is_cargo_offline_dep_error(&combined) {
                                return TestExecResult { passed: false, output: combined.chars().take(1800).collect(), duration_ms: ms() };
                            }
                            fell_back_from_offline_cargo = true;
                        } else if !run_tests {
                            return TestExecResult { passed: true, output: "cargo check ok".into(), duration_ms: ms() };
                        } else {
                            match Command::new("cargo")
                                .args(["test", "--offline", "--no-fail-fast", "--manifest-path", &manifest_str])
                                .stdin(Stdio::null())
                                .output()
                            {
                                Ok(test_out) => {
                                    let tcomb = format!(
                                        "{}{}",
                                        String::from_utf8_lossy(&test_out.stdout),
                                        String::from_utf8_lossy(&test_out.stderr)
                                    )
                                    .trim()
                                    .to_string();
                                    if test_out.status.success() {
                                        return TestExecResult { passed: true, output: "cargo check + cargo test ok".into(), duration_ms: ms() };
                                    }
                                    if !is_cargo_offline_dep_error(&tcomb) {
                                        return TestExecResult { passed: false, output: tcomb.chars().take(1800).collect(), duration_ms: ms() };
                                    }
                                    fell_back_from_offline_cargo = true;
                                }
                                Err(e) => {
                                    return TestExecResult {
                                        passed: false,
                                        output: format!("failed to run cargo test: {e}"),
                                        duration_ms: ms(),
                                    };
                                }
                            }
                        }
                    }
                    Err(_) => {}
                }
            }
            static RUSTC_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = RUSTC_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp_dir = std::env::temp_dir().join(format!("penelope-rustc-{}-{seq}", std::process::id()));
            let _ = std::fs::create_dir_all(&tmp_dir);
            let rustc_out = Command::new("rustc")
                .args(["--edition", "2021", "--crate-type", "lib", "--emit=metadata", "--out-dir"])
                .arg(&tmp_dir)
                .arg(&abs)
                .stdin(Stdio::null())
                .output();
            let _ = std::fs::remove_dir_all(&tmp_dir);
            match rustc_out {
                Ok(out) => {
                    let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).trim().to_string();
                    if out.status.success() {
                        return TestExecResult { passed: true, output: "rustc metadata check ok".into(), duration_ms: ms() };
                    }
                    if fell_back_from_offline_cargo && rustc_only_missing_external_crates(&combined) {
                        return TestExecResult {
                            passed: true,
                            output: "rustc syntax/type check ok (offline external crates skipped)".into(),
                            duration_ms: ms(),
                        };
                    }
                    TestExecResult { passed: false, output: combined.chars().take(1800).collect(), duration_ms: ms() }
                }
                Err(e) => TestExecResult {
                    passed: false,
                    output: if fell_back_from_offline_cargo {
                        format!("cargo offline dep resolution failed and rustc could not run: {e}")
                    } else {
                        format!("failed to spawn rustc: {e}")
                    },
                    duration_ms: ms(),
                },
            }
        }
        "ts" | "tsx" | "mts" | "cts" => {
            let tsc_res = if let Some(tsconfig) = find_ancestor_file(&abs, "tsconfig.json", work_root) {
                Command::new("tsc")
                    .args(["--noEmit", "-p", &tsconfig.to_string_lossy()])
                    .stdin(Stdio::null())
                    .output()
            } else {
                Command::new("tsc")
                    .args(["--noEmit"])
                    .arg(&abs)
                    .stdin(Stdio::null())
                    .output()
            };
            match tsc_res {
                Ok(out) => {
                    let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).trim().to_string();
                    TestExecResult {
                        passed: out.status.success(),
                        output: if out.status.success() { "tsc --noEmit ok".into() } else { combined.chars().take(1800).collect() },
                        duration_ms: ms(),
                    }
                }
                Err(e) => TestExecResult {
                    passed: false,
                    output: format!("failed to spawn tsc: {e}"),
                    duration_ms: ms(),
                },
            }
        }
        "js" | "mjs" | "cjs" => {
            match Command::new("node")
                .args(["--check"])
                .arg(&abs)
                .current_dir(work_root)
                .stdin(Stdio::null())
                .output()
            {
                Ok(chk) if !chk.status.success() => {
                    let combined = format!("{}{}", String::from_utf8_lossy(&chk.stdout), String::from_utf8_lossy(&chk.stderr)).trim().to_string();
                    return TestExecResult { passed: false, output: combined.chars().take(1800).collect(), duration_ms: ms() };
                }
                Ok(_) => {}
                Err(e) => {
                    return TestExecResult {
                        passed: false,
                        output: format!("failed to spawn node: {e}"),
                        duration_ms: ms(),
                    };
                }
            }
            let trimmed = test_snippet.trim();
            if !trimmed.is_empty() {
                match Command::new("node")
                    .args(["-e", trimmed])
                    .current_dir(work_root)
                    .stdin(Stdio::null())
                    .output()
                {
                    Ok(out) => {
                        let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).trim().to_string();
                        if !out.status.success() {
                            return TestExecResult { passed: false, output: combined.chars().take(1800).collect(), duration_ms: ms() };
                        }
                        return TestExecResult { passed: true, output: if combined.is_empty() { "node check + test ok".into() } else { combined.chars().take(1800).collect() }, duration_ms: ms() };
                    }
                    Err(e) => {
                        return TestExecResult {
                            passed: false,
                            output: format!("failed to spawn node: {e}"),
                            duration_ms: ms(),
                        };
                    }
                }
            }
            TestExecResult { passed: true, output: format!("node --check ok ({ext})"), duration_ms: ms() }
        }
        "java" => {
            static JAVAC_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = JAVAC_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp_dir = std::env::temp_dir().join(format!("penelope-javac-{}-{seq}", std::process::id()));
            let _ = std::fs::create_dir_all(&tmp_dir);
            let javac_res = Command::new("javac")
                .args(["-sourcepath", &work_root.to_string_lossy(), "-d", &tmp_dir.to_string_lossy()])
                .arg(&abs)
                .stdin(Stdio::null())
                .output();
            let _ = std::fs::remove_dir_all(&tmp_dir);
            match javac_res {
                Ok(out) => {
                    let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).trim().to_string();
                    TestExecResult {
                        passed: out.status.success(),
                        output: if out.status.success() { "javac ok".into() } else { combined.chars().take(1800).collect() },
                        duration_ms: ms(),
                    }
                }
                Err(e) => TestExecResult {
                    passed: false,
                    output: format!("failed to spawn javac: {e}"),
                    duration_ms: ms(),
                },
            }
        }
        _ => TestExecResult { passed: true, output: format!("syntax check ok ({})", if ext.is_empty() { "file" } else { &ext }), duration_ms: ms() },
    }
}

/// Runs a Python or polyglot test snippet against `work_root`.
pub fn execute_python_test(
    work_root: &Path,
    rel_path: &str,
    test_snippet: &str,
) -> TestExecResult {
    let started = Instant::now();
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext != "py" {
        return verify_non_python_module(work_root, rel_path, test_snippet);
    }
    let trimmed = test_snippet.trim();
    if trimmed.is_empty() {
        let abs = work_root.join(rel_path);
        return match validate_syntax_file(&abs) {
            Ok(()) => TestExecResult {
                passed: true,
                output: "syntax check ok".into(),
                duration_ms: started.elapsed().as_millis() as u64,
            },
            Err(err) => TestExecResult {
                passed: false,
                output: err,
                duration_ms: started.elapsed().as_millis() as u64,
            },
        };
    }

    let dj_prefix = django_bootstrap_prefix(work_root);
    let mod_prefix = python_module_import_prefix(rel_path);
    let self_harness = if !trimmed.contains("class ") && trimmed.contains("self.") {
        "import unittest as _pen_ut\nclass _PenSelf(_pen_ut.TestCase):\n    pass\nself = _PenSelf()\n"
    } else {
        ""
    };
    let script = format!("{dj_prefix}{mod_prefix}{self_harness}\n{trimmed}\n");
    let py_bin = resolve_python_bin(work_root);
    let mut cmd = Command::new(&py_bin);
    cmd.arg("-B")
        .arg("-")
        .current_dir(work_root)
        .env("PYTHONPATH", work_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return TestExecResult {
                passed: false,
                output: format!("failed to spawn python3 test runner: {e}"),
                duration_ms: started.elapsed().as_millis() as u64,
            }
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(script.as_bytes());
    }
    let out_reader = child.stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut s, &mut buf);
            buf
        })
    });
    let err_reader = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut s, &mut buf);
            buf
        })
    });
    let timeout = std::time::Duration::from_secs(15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = crate::platform::kill_tree(child.id() as u64);
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("slot test timed out after 15s".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => break Err(format!("python3 test runner wait error: {e}")),
        }
    };
    let status = match status {
        Ok(st) => st,
        Err(msg) => {
            // Drop reader JoinHandles without blocking on any orphaned pipe holders.
            drop(out_reader);
            drop(err_reader);
            return TestExecResult {
                passed: false,
                output: msg,
                duration_ms: started.elapsed().as_millis() as u64,
            };
        }
    };
    let stdout_bytes = out_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr_bytes = err_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let mut combined = String::from_utf8_lossy(&stdout_bytes).to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    if !stderr.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    let clipped: String = combined.trim().chars().take(1800).collect();
    TestExecResult {
        passed: status.success(),
        output: if clipped.is_empty() {
            if status.success() {
                "slot test passed".into()
            } else {
                format!("slot test exited with {:?}", status.code())
            }
        } else {
            clipped
        },
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

/// Builds a targeted per-slot `pytest -k '<func>'` command from an external `--check` command.
/// Combines cleanly with an existing `-k` expression and rejects unsafe `func_name` inputs.
pub fn build_pytest_slot_check_cmd(external_check_cmd: &str, func_name: &str) -> Option<String> {
    let cmd = external_check_cmd.trim();
    let fn_clean = func_name.trim();
    if cmd.is_empty()
        || !cmd.contains("pytest")
        || fn_clean.is_empty()
        || !fn_clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }

    // Check for existing `-k '...'`, `-k "..."`, or `-k expr` flag.
    let bytes = cmd.as_bytes();
    for (idx, _) in cmd.match_indices("-k") {
        let ok_before = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
        let after = &cmd[idx + 2..];
        let ok_after = after.starts_with(char::is_whitespace);
        if !(ok_before && ok_after) {
            continue;
        }
        let ws_len = after.len() - after.trim_start().len();
        let val_start = idx + 2 + ws_len;
        let rest = &cmd[val_start..];
        if let Some(q) = rest.chars().next().filter(|c| *c == '\'' || *c == '"') {
            if let Some(end_rel) = rest[1..].find(q) {
                let existing_expr = rest[1..1 + end_rel].trim();
                let tail = &rest[1 + end_rel + 1..];
                let combined = if existing_expr.is_empty() {
                    format!("-k '{fn_clean}'")
                } else {
                    format!("-k '{fn_clean} and ({existing_expr})'")
                };
                return Some(format!("{}{}{}", &cmd[..idx], combined, tail));
            }
        } else if !rest.is_empty() {
            let tok_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let existing_expr = rest[..tok_end].trim();
            let tail = &rest[tok_end..];
            let combined = if existing_expr.is_empty() {
                format!("-k '{fn_clean}'")
            } else {
                format!("-k '{fn_clean} and ({existing_expr})'")
            };
            return Some(format!("{}{}{}", &cmd[..idx], combined, tail));
        }
    }

    Some(format!("{cmd} -k '{fn_clean}'"))
}

fn is_safe_slot_func_name(func_name: &str) -> Option<&str> {
    let clean = func_name.trim();
    if clean.is_empty() || !clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        None
    } else {
        Some(clean)
    }
}

/// Builds a targeted per-slot `cargo test <func>` command from an external `--check` command.
/// Inserts `<func>` before any `--` test-harness separator while rejecting unsafe names.
pub fn build_cargo_slot_check_cmd(external_check_cmd: &str, func_name: &str) -> Option<String> {
    let cmd = external_check_cmd.trim();
    let fn_clean = is_safe_slot_func_name(func_name)?;
    if cmd.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    let has_cargo_test = tokens.iter().enumerate().any(|(i, tok)| {
        let bin = tok.rsplit('/').next().unwrap_or(tok);
        if bin != "cargo" {
            return false;
        }
        let mut j = i + 1;
        if tokens.get(j).is_some_and(|t| t.starts_with('+')) {
            j += 1;
        }
        tokens.get(j).copied() == Some("test")
    });
    if !has_cargo_test {
        return None;
    }
    let bytes = cmd.as_bytes();
    for (idx, _) in cmd.match_indices("--") {
        let ok_before = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
        let after = &cmd[idx + 2..];
        let ok_after = after.is_empty() || after.starts_with(char::is_whitespace);
        if ok_before && ok_after {
            let head = cmd[..idx].trim_end();
            let tail = &cmd[idx..];
            return Some(format!("{head} {fn_clean} {tail}"));
        }
    }
    Some(format!("{cmd} {fn_clean}"))
}

/// Builds a targeted per-slot `unittest -k '<func>'` command from an external `--check` command.
pub fn build_unittest_slot_check_cmd(external_check_cmd: &str, func_name: &str) -> Option<String> {
    let cmd = external_check_cmd.trim();
    let fn_clean = is_safe_slot_func_name(func_name)?;
    if cmd.is_empty() || !cmd.contains("unittest") || cmd.contains("pytest") {
        return None;
    }
    let bytes = cmd.as_bytes();
    for (idx, _) in cmd.match_indices("-k") {
        let ok_before = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
        let after = &cmd[idx + 2..];
        if ok_before && after.starts_with(char::is_whitespace) {
            // Preserve user's explicit unittest `-k` filter without duplicating `-k`
            return Some(cmd.to_string());
        }
    }
    Some(format!("{cmd} -k '{fn_clean}'"))
}

/// True when a traceback is caused solely by missing isolated framework bootstrap
/// (Django/Flask/FastAPI/SQLAlchemy/Pydantic) rather than a code or test defect.
pub fn is_environment_bootstrap_error(output: &str) -> bool {
    const REAL_CODE_ERRORS: &[&str] = &[
        "SyntaxError",
        "IndentationError",
        "NameError",
        "TypeError",
        "AssertionError",
        "KeyError",
        "ValueError",
        "AttributeError",
        "ZeroDivisionError",
        "IndexError",
        "FieldError",
    ];
    if REAL_CODE_ERRORS.iter().any(|e| output.contains(e)) {
        return false;
    }
    const BOOTSTRAP_MARKERS: &[&str] = &[
        "ImproperlyConfigured",
        "AppRegistryNotReady",
        "DJANGO_SETTINGS_MODULE",
        "ModuleNotFoundError: No module named 'django'",
        "ModuleNotFoundError: No module named 'flask'",
        "ModuleNotFoundError: No module named 'fastapi'",
        "ModuleNotFoundError: No module named 'sqlalchemy'",
        "ModuleNotFoundError: No module named 'pydantic'",
    ];
    BOOTSTRAP_MARKERS.iter().any(|m| output.contains(m))
}

pub(crate) fn run_shell_command_bounded(work_root: &Path, shell_cmd: &str, timeout_secs: u64) -> (Option<i32>, String, u64) {
    let started = Instant::now();
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", shell_cmd]);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.args(["-c", shell_cmd]);
        c
    };
    cmd.current_dir(work_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return (
                None,
                format!("failed to spawn command `{shell_cmd}`: {e}"),
                started.elapsed().as_millis() as u64,
            );
        }
    };
    let out_reader = child.stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut s, &mut buf);
            buf
        })
    });
    let err_reader = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut s, &mut buf);
            buf
        })
    });
    let timeout = std::time::Duration::from_secs(timeout_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = crate::platform::kill_tree(child.id() as u64);
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("slot test timed out after {timeout_secs}s"));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => break Err(format!("slot test wait error: {e}")),
        }
    };
    let dur = started.elapsed().as_millis() as u64;
    match status {
        Ok(st) => {
            let stdout_bytes = out_reader.and_then(|h| h.join().ok()).unwrap_or_default();
            let stderr_bytes = err_reader.and_then(|h| h.join().ok()).unwrap_or_default();
            let mut combined = String::from_utf8_lossy(&stdout_bytes).to_string();
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            if !stderr.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&stderr);
            }
            let total_chars = combined.trim().chars().count();
            let clipped: String = if total_chars > 1800 {
                combined.trim().chars().skip(total_chars - 1800).collect()
            } else {
                combined.trim().to_string()
            };
            (st.code(), clipped, dur)
        }
        Err(msg) => {
            drop(out_reader);
            drop(err_reader);
            (None, msg, dur)
        }
    }
}

fn cargo_output_ran_zero_tests(output: &str) -> bool {
    let mut saw_running_line = false;
    for line in output.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("running ") {
            if let Some(num_str) = rest.split_whitespace().next() {
                if let Ok(n) = num_str.parse::<usize>() {
                    saw_running_line = true;
                    if n > 0 {
                        return false;
                    }
                }
            }
        }
    }
    saw_running_line
}

fn with_django_reuse_db(work_root: &Path, pytest_cmd: String) -> String {
    if work_root.join("manage.py").is_file()
        && !pytest_cmd.contains("--reuse-db")
        && !pytest_cmd.contains("--create-db")
    {
        format!("{pytest_cmd} --reuse-db")
    } else {
        pytest_cmd
    }
}

/// Runs the isolated unit test for a single slot (`Nostos` pure tool execution, zero LLM reasoning),
/// preferring targeted `pytest -k` execution when an external pytest check command is configured.
pub fn run_slot_test_with_check(
    work_root: &Path,
    rel_path: &str,
    slot: &SlotSpec,
    external_check_cmd: Option<&str>,
) -> TestExecResult {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "rs" {
        let targeted_cargo = external_check_cmd
            .and_then(|ext_cmd| build_cargo_slot_check_cmd(ext_cmd, &slot.func_name));
        let base_res = verify_non_python_module_with_mode(
            work_root,
            rel_path,
            &slot.unit_test_code,
            targeted_cargo.is_none(),
        );
        if !base_res.passed {
            return base_res;
        }
        if let Some(cargo_cmd) = targeted_cargo {
            let (code, output, dur) = run_shell_command_bounded(work_root, &cargo_cmd, 35);
            if code == Some(0) {
                if cargo_output_ran_zero_tests(&output) {
                    return TestExecResult {
                        passed: true,
                        output: format!(
                            "{}; cargo test '{}' matched 0 tests (full suite deferred to module verify)",
                            base_res.output, slot.func_name
                        ),
                        duration_ms: dur,
                    };
                }
                return TestExecResult {
                    passed: true,
                    output: if output.is_empty() {
                        format!("cargo test '{}' ok", slot.func_name)
                    } else {
                        output
                    },
                    duration_ms: dur,
                };
            }
            return TestExecResult {
                passed: false,
                output: if output.is_empty() {
                    format!("cargo test '{}' exited with {:?}", slot.func_name, code)
                } else {
                    output
                },
                duration_ms: dur,
            };
        }
        return base_res;
    }
    if ext == "py" {
        if let Err(err) = validate_syntax_file(&work_root.join(rel_path)) {
            return TestExecResult {
                passed: false,
                output: err,
                duration_ms: 0,
            };
        }
        if let Some(ext_cmd) = external_check_cmd {
            if let Some(raw_targeted_cmd) = build_pytest_slot_check_cmd(ext_cmd, &slot.func_name) {
                let targeted_cmd = with_django_reuse_db(work_root, raw_targeted_cmd);
                let (code, output, dur) = run_shell_command_bounded(work_root, &targeted_cmd, 25);
                if code == Some(0) {
                    return TestExecResult {
                        passed: true,
                        output: if output.is_empty() {
                            format!("pytest -k '{}' ok", slot.func_name)
                        } else {
                            output
                        },
                        duration_ms: dur,
                    };
                }
                if code != Some(5) {
                    return TestExecResult {
                        passed: false,
                        output: if output.is_empty() {
                            format!("pytest -k '{}' exited with {:?}", slot.func_name, code)
                        } else {
                            output
                        },
                        duration_ms: dur,
                    };
                }
            } else if let Some(ut_cmd) = build_unittest_slot_check_cmd(ext_cmd, &slot.func_name) {
                let (code, output, dur) = run_shell_command_bounded(work_root, &ut_cmd, 25);
                let ran_zero = code == Some(5) || output.contains("Ran 0 tests");
                if !ran_zero {
                    if code == Some(0) {
                        return TestExecResult {
                            passed: true,
                            output: if output.is_empty() {
                                format!("unittest -k '{}' ok", slot.func_name)
                            } else {
                                output
                            },
                            duration_ms: dur,
                        };
                    }
                    return TestExecResult {
                        passed: false,
                        output: if output.is_empty() {
                            format!("unittest -k '{}' exited with {:?}", slot.func_name, code)
                        } else {
                            output
                        },
                        duration_ms: dur,
                    };
                }
            }
        }
    }
    let res = execute_python_test(work_root, rel_path, &slot.unit_test_code);
    if !res.passed
        && ext == "py"
        && external_check_cmd.is_some()
        && is_environment_bootstrap_error(&res.output)
        && validate_syntax_file(&work_root.join(rel_path)).is_ok()
    {
        return TestExecResult {
            passed: true,
            output: "slot syntax ok; isolated runner deferred to external check (framework bootstrap env)".into(),
            duration_ms: res.duration_ms,
        };
    }
    res
}

/// Runs the isolated unit test for a single slot (`Nostos` pure tool execution, zero LLM reasoning).
pub fn run_slot_test(work_root: &Path, rel_path: &str, slot: &SlotSpec) -> TestExecResult {
    run_slot_test_with_check(work_root, rel_path, slot, None)
}

/// Executes initial slot generation (`temperature = 0.15`) followed by at most
/// `max_local_retries` (typically `1`) targeted micro-repair on `Telemach` (`temperature = 0.35`).
#[allow(clippy::too_many_arguments)]
pub fn execute_slot_with_micro_repair(
    backend: &dyn LtpInferenceBackend,
    patcher: &mut TransactionalAstPatcher,
    work_root: &Path,
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    max_local_retries: u8,
    base_cfg: &SlotFillConfig,
    micro_repair_temp: f32,
) -> Result<SlotLocalOutcome, String> {
    execute_slot_with_micro_repair_checked(
        backend,
        patcher,
        work_root,
        skeleton,
        slot,
        one_hop_context,
        max_local_retries,
        base_cfg,
        micro_repair_temp,
        None,
    )
}

/// Same as `execute_slot_with_micro_repair`, with optional `external_check_cmd` for targeted `pytest -k` per-slot tests.
#[allow(clippy::too_many_arguments)]
pub fn execute_slot_with_micro_repair_checked(
    backend: &dyn LtpInferenceBackend,
    patcher: &mut TransactionalAstPatcher,
    work_root: &Path,
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    max_local_retries: u8,
    base_cfg: &SlotFillConfig,
    micro_repair_temp: f32,
    external_check_cmd: Option<&str>,
) -> Result<SlotLocalOutcome, String> {
    execute_slot_with_micro_repair_checked_with_mode(
        backend,
        patcher,
        work_root,
        skeleton,
        slot,
        one_hop_context,
        max_local_retries,
        base_cfg,
        micro_repair_temp,
        external_check_cmd,
        ExecutionMode::Batch,
    )
}

/// Fault-conditioned micro-repair loop parameterized by `ExecutionMode` (`Interactive` vs `Batch`)
/// for Beta-Binomial Bayesian early-stopping escalation.
#[allow(clippy::too_many_arguments)]
pub fn execute_slot_with_micro_repair_checked_with_mode(
    backend: &dyn LtpInferenceBackend,
    patcher: &mut TransactionalAstPatcher,
    work_root: &Path,
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    max_local_retries: u8,
    base_cfg: &SlotFillConfig,
    micro_repair_temp: f32,
    external_check_cmd: Option<&str>,
    mode: ExecutionMode,
) -> Result<SlotLocalOutcome, String> {
    let mut attempts = Vec::new();
    let mut last_error: Option<String> = None;
    let mut prev_code: Option<String> = None;
    let total_local_passes = 1usize + usize::from(max_local_retries);
    let mut failures_k = 0usize;

    for pass in 0..total_local_passes {
        let mut cfg = base_cfg.clone();
        if pass == 1 {
            cfg.temperature = micro_repair_temp;
        } else if pass >= 2 {
            cfg.temperature = (micro_repair_temp + 0.30).clamp(0.45, 0.70);
        }
        let fill = match fill_slot_with_attempt(
            backend,
            TriangleRole::Telemach,
            SYSTEM_SLOT_SURGEON,
            skeleton,
            slot,
            one_hop_context,
            last_error.as_deref(),
            prev_code.as_deref(),
            &cfg,
        ) {
            Ok(f) => f,
            Err(e) => {
                failures_k += 1;
                let err_class = classify_error(&e, false);
                last_error = Some(e);
                if pass + 1 < total_local_passes
                    && !bayesian_should_continue_local(err_class, failures_k, 0, mode).0
                {
                    break;
                }
                continue;
            }
        };
        let mut attempt_tele = SlotAttemptTelemetry {
            role: TriangleRole::Telemach,
            in_tokens: fill.total_in_tokens,
            out_tokens: fill.total_out_tokens,
            latency_ms: fill.total_latency_ms,
            continuations_used: fill.continuations_used,
            prompt: fill.prompt.clone(),
            code: fill.code.clone(),
            error: None,
        };
        if prev_code.as_deref() == Some(fill.code.as_str()) {
            failures_k += 1;
            let err_prefix = last_error.take().unwrap_or_default();
            attempt_tele.error = Some(if err_prefix.is_empty() {
                "duplicate slot attempt".into()
            } else {
                err_prefix.clone()
            });
            attempts.push(attempt_tele);
            let (cont, _, _) = bayesian_should_continue_local(ErrorClass::Duplicate, failures_k, 0, mode);
            if pass + 1 < total_local_passes && cont {
                last_error = Some(format!(
                    "{err_prefix}\nCRITICAL: Your previous retry repeated the exact same buggy code. Write a DIFFERENT implementation."
                ));
                continue;
            }
            last_error = if err_prefix.is_empty() { None } else { Some(err_prefix) };
            // Duplicate code on final retry or below Bayesian stopping boundary: break to escalate immediately.
            break;
        }
        prev_code = Some(fill.code.clone());

        match patcher.patch_slot(work_root, &skeleton.file_path, slot, &fill.code)? {
            PatchOutcome::SyntaxError { error, .. } => {
                failures_k += 1;
                let err_class = classify_error(&error, false);
                attempt_tele.error = Some(error.clone());
                attempts.push(attempt_tele);
                last_error = Some(error);
                if pass + 1 < total_local_passes
                    && !bayesian_should_continue_local(err_class, failures_k, 0, mode).0
                {
                    break;
                }
            }
            PatchOutcome::Applied { .. } => {
                let test_res = run_slot_test_with_check(
                    work_root,
                    &skeleton.file_path,
                    slot,
                    external_check_cmd,
                );
                if test_res.passed {
                    attempts.push(attempt_tele);
                    return Ok(SlotLocalOutcome {
                        passed_locally: true,
                        micro_repaired: pass > 0,
                        last_error: None,
                        last_code: prev_code,
                        attempts,
                    });
                }
                failures_k += 1;
                let err_class = classify_error(&test_res.output, false);
                attempt_tele.error = Some(test_res.output.clone());
                attempts.push(attempt_tele);
                last_error = Some(test_res.output);
                if pass + 1 < total_local_passes
                    && !bayesian_should_continue_local(err_class, failures_k, 0, mode).0
                {
                    break;
                }
            }
        }
    }

    Ok(SlotLocalOutcome {
        passed_locally: false,
        micro_repaired: false,
        last_error,
        last_code: prev_code,
        attempts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triangle::backend::{CompletionRequest, CompletionResponse};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RepairSequenceBackend {
        step: AtomicUsize,
    }

    impl LtpInferenceBackend for RepairSequenceBackend {
        fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                assert!((req.temperature - 0.15).abs() < 0.01);
                Ok(CompletionResponse {
                    text: "return a - b;\n}\n```".into(),
                    finish_reason: "stop".into(),
                    in_tokens: 20,
                    out_tokens: 8,
                    latency_ms: 2,
                    is_local: true,
                })
            } else {
                assert!((req.temperature - 0.35).abs() < 0.01);
                Ok(CompletionResponse {
                    text: "return a + b;\n}\n```".into(),
                    finish_reason: "stop".into(),
                    in_tokens: 28,
                    out_tokens: 9,
                    latency_ms: 3,
                    is_local: true,
                })
            }
        }
    }

    #[test]
    fn micro_repair_recovers_after_one_failed_attempt_and_runs_js_test() {
        let dir = std::env::temp_dir().join(format!("penelope-tri-repair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let skel_code = "function add(a, b) {\n    // TODO\n}\nmodule.exports = { add };\n";
        std::fs::write(dir.join("sum.js"), skel_code).unwrap();
        let slot = SlotSpec {
            slot_id: "add".into(),
            file_path: "sum.js".into(),
            class_name: None,
            func_name: "add".into(),
            signature: "function add(a, b) {".into(),
            indent: String::new(),
            description: "sum two numbers".into(),
            unit_test_code: "const { add } = require('./sum'); if (add(4, 5) !== 9) process.exit(1);".into(),
            ..Default::default()
        };
        let skel = ModuleSkeleton {
            file_path: "sum.js".into(),
            header_imports: String::new(),
            skeleton_code: skel_code.into(),
            slots: vec![slot.clone()],
            rules: String::new(),
            module_integration_test: String::new(),
        };
        let mut patcher = TransactionalAstPatcher::default();
        let outcome = execute_slot_with_micro_repair(
            &RepairSequenceBackend { step: AtomicUsize::new(0) },
            &mut patcher,
            &dir,
            &skel,
            &slot,
            "",
            1,
            &SlotFillConfig::default(),
            0.35,
        )
        .unwrap();
        assert!(outcome.passed_locally, "last_error={:?}", outcome.last_error);
        assert!(outcome.micro_repaired);
        assert_eq!(outcome.attempts.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_non_python_module_runs_real_cargo_test_on_rust_crate() {
        let dir = std::env::temp_dir().join(format!("penelope-rs-test-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"tmp_gate_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a - b }\n#[cfg(test)] mod tests { #[test] fn works() { assert_eq!(super::add(2, 3), 5); } }\n",
        )
        .unwrap();
        let fail_res = verify_non_python_module(&dir, "src/lib.rs", "");
        assert!(!fail_res.passed, "failing Rust test must fail gate: {}", fail_res.output);

        std::fs::write(
            dir.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[cfg(test)] mod tests { #[test] fn works() { assert_eq!(super::add(2, 3), 5); } }\n",
        )
        .unwrap();
        let pass_res = verify_non_python_module(&dir, "src/lib.rs", "");
        assert!(pass_res.passed, "passing Rust test must pass gate: {}", pass_res.output);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_non_python_module_catches_js_and_standalone_rust_syntax_errors() {
        let dir = std::env::temp_dir().join(format!("penelope-poly-syntax-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bad.js"), "function x( { return 1; }\n").unwrap();
        let js_res = verify_non_python_module(&dir, "bad.js", "");
        assert!(!js_res.passed, "broken JS syntax must fail gate even without test snippet");

        std::fs::write(dir.join("bad.rs"), "pub fn broken( -> i32 { }\n").unwrap();
        let rs_res = verify_non_python_module(&dir, "bad.rs", "");
        assert!(!rs_res.passed, "broken standalone Rust syntax must fail gate");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_python_bin_and_django_bootstrap_detect_workspace_venv() {
        let dir = std::env::temp_dir().join(format!("penelope-py-venv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".venv/bin")).unwrap();
        std::fs::write(dir.join(".venv/bin/python"), "#!/bin/sh\n").unwrap();
        std::fs::write(
            dir.join("manage.py"),
            "import os\nos.environ.setdefault('DJANGO_SETTINGS_MODULE', 'core.settings')\n",
        )
        .unwrap();
        let resolved = resolve_python_bin(&dir);
        assert!(resolved.ends_with(".venv/bin/python"), "{resolved}");
        let boot = django_bootstrap_prefix(&dir);
        assert!(boot.contains("core.settings") && boot.contains("django.setup()"), "{boot}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_pytest_slot_check_cmd_combines_existing_k_and_guards_names() {
        assert_eq!(
            build_pytest_slot_check_cmd(
                ".venv/bin/pytest tests/test_triangle_analytics.py -k 'not api_triangle_summary' -q",
                "compute_savings_pct"
            )
            .as_deref(),
            Some(".venv/bin/pytest tests/test_triangle_analytics.py -k 'compute_savings_pct and (not api_triangle_summary)' -q")
        );
        assert_eq!(
            build_pytest_slot_check_cmd("pytest -q", "is_local_event").as_deref(),
            Some("pytest -q -k 'is_local_event'")
        );
        assert_eq!(build_pytest_slot_check_cmd("cargo test", "foo"), None);
        assert_eq!(build_pytest_slot_check_cmd("pytest", "foo; rm -rf /"), None);

        assert!(is_environment_bootstrap_error("django.core.exceptions.ImproperlyConfigured: missing"));
        assert!(is_environment_bootstrap_error("ModuleNotFoundError: No module named 'django'"));
        assert!(!is_environment_bootstrap_error("AssertionError: expected 10 == 20"));
        assert!(!is_environment_bootstrap_error("SyntaxError: invalid syntax"));

        let dir = std::env::temp_dir().join(format!("penelope-reuse-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(with_django_reuse_db(&dir, "pytest -q".into()), "pytest -q");
        std::fs::write(dir.join("manage.py"), "# django\n").unwrap();
        assert_eq!(with_django_reuse_db(&dir, "pytest -q".into()), "pytest -q --reuse-db");
        assert_eq!(with_django_reuse_db(&dir, "pytest --reuse-db -q".into()), "pytest --reuse-db -q");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_cargo_and_unittest_slot_check_cmds_handle_args_and_reject_unsafe_names() {
        assert_eq!(
            build_cargo_slot_check_cmd("cargo test --offline", "compute_slot").as_deref(),
            Some("cargo test --offline compute_slot")
        );
        assert_eq!(
            build_cargo_slot_check_cmd("cargo test -p demo -- --nocapture", "compute_slot").as_deref(),
            Some("cargo test -p demo compute_slot -- --nocapture")
        );
        assert_eq!(build_cargo_slot_check_cmd("cargo test", "foo; cat /etc/passwd"), None);
        assert_eq!(build_cargo_slot_check_cmd("pytest -q", "compute_slot"), None);

        assert_eq!(
            build_unittest_slot_check_cmd("python3 -m unittest discover -s tests", "parse_item").as_deref(),
            Some("python3 -m unittest discover -s tests -k 'parse_item'")
        );
        assert_eq!(build_unittest_slot_check_cmd("python3 -m unittest", "bad name"), None);

        // Non-Python .rs slot test with broken syntax rejects before running external cargo check
        let dir = std::env::temp_dir().join(format!("penelope-rs-slot-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn broken( { \n").unwrap();
        let dummy_slot = SlotSpec {
            slot_id: "s1".into(),
            file_path: "src/lib.rs".into(),
            func_name: "broken".into(),
            signature: "pub fn broken()".into(),
            ..Default::default()
        };
        let res = run_slot_test_with_check(&dir, "src/lib.rs", &dummy_slot, Some("cargo test"));
        assert!(!res.passed, "expected syntax/compile failure: {}", res.output);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct ThreePassReflectionBackend {
        calls: std::sync::Mutex<Vec<(f32, String)>>,
    }

    impl LtpInferenceBackend for ThreePassReflectionBackend {
        fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
            let prompt = req.messages.last().map(|m| m.content.as_str()).unwrap_or("");
            let mut calls = self.calls.lock().unwrap();
            let idx = calls.len();
            calls.push((req.temperature, prompt.to_string()));
            let reply = match idx {
                // Pass 0 (temp 0.0): buggy code
                0 => "    return a - b\n```",
                // Pass 1 (temp 0.25): repeats same buggy code -> triggers CRITICAL repeat warning + pass 2!
                1 => "    return a - b\n```",
                // Pass 2 (temp >= 0.45): sees previous attempt + assertion + CRITICAL hint -> succeeds!
                _ => "    return a + b\n```",
            };
            Ok(CompletionResponse {
                text: reply.into(),
                finish_reason: "stop".into(),
                in_tokens: 30,
                out_tokens: 10,
                latency_ms: 2,
                is_local: true,
            })
        }
    }

    #[test]
    fn three_pass_reflection_handles_duplicate_code_and_escalates_temperature() {
        let dir = std::env::temp_dir().join(format!("penelope-tri-reflect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let skel_code = "def add(a: int, b: int) -> int:\n    pass\n";
        std::fs::write(dir.join("calc.py"), skel_code).unwrap();
        let slot = SlotSpec {
            slot_id: "calc.py::add".into(),
            file_path: "calc.py".into(),
            class_name: None,
            func_name: "add".into(),
            signature: "def add(a: int, b: int) -> int:".into(),
            indent: "".into(),
            description: "add a and b".into(),
            unit_test_code: "assert add(3, 4) == 7".into(),
            ..Default::default()
        };
        let skel = ModuleSkeleton {
            file_path: "calc.py".into(),
            header_imports: "".into(),
            skeleton_code: skel_code.into(),
            slots: vec![slot.clone()],
            rules: String::new(),
            module_integration_test: "".into(),
        };
        let backend = ThreePassReflectionBackend {
            calls: std::sync::Mutex::new(Vec::new()),
        };
        let mut patcher = TransactionalAstPatcher::default();
        let mut cfg = SlotFillConfig::default();
        cfg.temperature = 0.0;
        let outcome = execute_slot_with_micro_repair_checked(
            &backend,
            &mut patcher,
            &dir,
            &skel,
            &slot,
            "",
            2,
            &cfg,
            0.25,
            None,
        )
        .unwrap();
        assert!(outcome.passed_locally, "expected pass on 3rd attempt: {:?}", outcome);
        assert!(outcome.micro_repaired);
        assert_eq!(outcome.attempts.len(), 3);
        let calls = backend.calls.lock().unwrap();
        assert!((calls[0].0 - 0.0).abs() < 0.01);
        assert!((calls[1].0 - 0.25).abs() < 0.01);
        assert!(calls[2].0 >= 0.45, "pass 2 temperature={}", calls[2].0);
        assert!(calls[1].1.contains("Your Previous Attempt"), "{}", calls[1].1);
        assert!(calls[2].1.contains("CRITICAL: Your previous retry repeated"), "{}", calls[2].1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_non_python_module_rejects_broken_rust_even_when_cargo_fails_offline_deps() {
        let dir = std::env::temp_dir().join(format!("penelope-rs-offline-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"tmp_offline_gate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nnonexistent_offline_pkg_xyz = \"99.0.0\"\n",
        )
        .unwrap();

        // Broken Rust code alongside an unresolvable external crate must still fail via rustc fallback.
        std::fs::write(
            dir.join("src/lib.rs"),
            "use nonexistent_offline_pkg_xyz::Thing;\npub fn broken() -> i32 { \"not_an_int\" }\n",
        )
        .unwrap();
        let bad_res = verify_non_python_module(&dir, "src/lib.rs", "");
        assert!(
            !bad_res.passed,
            "broken Rust code must fail gate instead of returning 'rust delimiter check ok': {}",
            bad_res.output
        );

        // Balanced-delimiter syntax error must also fail via rustc fallback.
        std::fs::write(
            dir.join("src/lib.rs"),
            "pub fn broken_sig(: i32) -> i32 { 1 }\n",
        )
        .unwrap();
        let bad_sig = verify_non_python_module(&dir, "src/lib.rs", "");
        assert!(!bad_sig.passed, "syntax error must fail gate: {}", bad_sig.output);

        // Valid Rust code whose only error in standalone rustc is missing external crate (E0432) passes offline fallback.
        std::fs::write(
            dir.join("src/lib.rs"),
            "use nonexistent_offline_pkg_xyz::Thing;\npub fn ok(x: i32) -> i32 { x + 1 }\n",
        )
        .unwrap();
        let ok_res = verify_non_python_module(&dir, "src/lib.rs", "");
        assert!(ok_res.passed, "valid Rust code with only missing external crate should pass offline fallback: {}", ok_res.output);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cargo_slot_check_rejects_non_test_subcommands_and_avoids_sibling_todo_panic() {
        assert_eq!(build_cargo_slot_check_cmd("cargo check --tests", "add"), None);
        assert_eq!(build_cargo_slot_check_cmd("cargo clippy --test integration", "add"), None);
        assert_eq!(
            build_cargo_slot_check_cmd("cargo +nightly test --offline", "add").as_deref(),
            Some("cargo +nightly test --offline add")
        );

        let dir = std::env::temp_dir().join(format!("penelope-rs-sibling-todo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"tmp_sibling_todo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/lib.rs"),
            r#"
pub fn add(a: i32, b: i32) -> i32 { a + b }
pub fn sub(_a: i32, _b: i32) -> i32 { todo!() }
#[cfg(test)]
mod tests {
    #[test]
    fn test_add() { assert_eq!(super::add(2, 3), 5); }
    #[test]
    fn test_sub() { assert_eq!(super::sub(5, 2), 3); }
}
"#,
        )
        .unwrap();
        let add_slot = SlotSpec {
            slot_id: "add".into(),
            file_path: "src/lib.rs".into(),
            func_name: "add".into(),
            signature: "pub fn add(a: i32, b: i32) -> i32".into(),
            ..Default::default()
        };
        let res = run_slot_test_with_check(&dir, "src/lib.rs", &add_slot, Some("cargo test --offline"));
        assert!(res.passed, "targeted cargo test must ignore unfilled sibling todo!(): {}", res.output);

        // When targeted cargo test matches 0 tests, handle safely with clear note.
        let nomatch_slot = SlotSpec {
            slot_id: "other".into(),
            file_path: "src/lib.rs".into(),
            func_name: "nonexistent_fn".into(),
            signature: "pub fn nonexistent_fn()".into(),
            ..Default::default()
        };
        let zero_res = run_slot_test_with_check(&dir, "src/lib.rs", &nomatch_slot, Some("cargo test --offline"));
        assert!(zero_res.passed && zero_res.output.contains("matched 0 tests"), "{}", zero_res.output);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unittest_falls_back_on_ran_zero_tests_and_timeout_kills_process_group() {
        let dir = std::env::temp_dir().join(format!("penelope-ut-zero-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("calc.py"), "def mul(a, b):\n    return a - b\n").unwrap();
        let slot = SlotSpec {
            slot_id: "calc.py::mul".into(),
            file_path: "calc.py".into(),
            func_name: "mul".into(),
            signature: "def mul(a, b):".into(),
            unit_test_code: "assert mul(3, 4) == 12".into(),
            ..Default::default()
        };
        // Simulated unittest returning exit 0 with "Ran 0 tests" must fall back to execute_python_test and fail on wrong mul().
        let res = run_slot_test_with_check(
            &dir,
            "calc.py",
            &slot,
            Some("python3 -c \"import sys; print('Ran 0 tests in 0.000s'); sys.exit(0)\" # unittest"),
        );
        assert!(!res.passed, "Ran 0 tests must fall back to slot unit_test_code and catch bug: {}", res.output);

        #[cfg(unix)]
        {
            // Spawning a grandchild (`sleep 30`) that inherits stdout/stderr must still return promptly on timeout.
            let started = std::time::Instant::now();
            let (code, out, _dur) = run_shell_command_bounded(&dir, "sleep 30 & wait", 1);
            assert_eq!(code, None);
            assert!(out.contains("timed out"), "{}", out);
            assert!(started.elapsed() < std::time::Duration::from_secs(5), "hung waiting on child pipe: {:?}", started.elapsed());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bayesian_stopping_boundary_differentiates_error_classes_and_execution_modes() {
        assert_eq!(classify_error("SyntaxError: expected ':'", false), ErrorClass::SyntaxIndent);
        assert_eq!(classify_error("IndentationError: unexpected indent", false), ErrorClass::SyntaxIndent);
        assert_eq!(classify_error("slot test timed out after 15s", false), ErrorClass::Timeout);
        assert_eq!(classify_error("ImportError: cannot import name 'x'", false), ErrorClass::Contract);
        assert_eq!(classify_error("AssertionError: 1 != 2", true), ErrorClass::Duplicate);
        assert_eq!(classify_error("AssertionError: 1 != 2", false), ErrorClass::Semantic);

        // Syntax/Indent continues in both Batch and Interactive after 1 failure
        let (syn_int, p_syn, th_int) = bayesian_should_continue_local(ErrorClass::SyntaxIndent, 1, 0, ExecutionMode::Interactive);
        let (syn_bat, _, th_bat) = bayesian_should_continue_local(ErrorClass::SyntaxIndent, 1, 0, ExecutionMode::Batch);
        assert!(syn_int && syn_bat, "p_syn={p_syn} th_int={th_int} th_bat={th_bat}");
        assert!(th_int > th_bat, "interactive must enforce stricter stopping threshold than batch");

        // Timeout & Contract escalate immediately in both modes
        assert!(!bayesian_should_continue_local(ErrorClass::Timeout, 1, 0, ExecutionMode::Batch).0);
        assert!(!bayesian_should_continue_local(ErrorClass::Timeout, 1, 0, ExecutionMode::Interactive).0);
        assert!(!bayesian_should_continue_local(ErrorClass::Contract, 1, 0, ExecutionMode::Batch).0);

        // Interactive mode halts early on duplicate code instead of burning pass 2
        let dir = std::env::temp_dir().join(format!("penelope-tri-bayes-dup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let skel_code = "def add(a: int, b: int) -> int:\n    pass\n";
        std::fs::write(dir.join("calc.py"), skel_code).unwrap();
        let slot = SlotSpec {
            slot_id: "calc.py::add".into(),
            file_path: "calc.py".into(),
            class_name: None,
            func_name: "add".into(),
            signature: "def add(a: int, b: int) -> int:".into(),
            indent: "".into(),
            description: "add".into(),
            unit_test_code: "assert add(3, 4) == 7".into(),
            ..Default::default()
        };
        let skel = ModuleSkeleton {
            file_path: "calc.py".into(),
            header_imports: "".into(),
            skeleton_code: skel_code.into(),
            slots: vec![slot.clone()],
            rules: String::new(),
            module_integration_test: "".into(),
        };
        let backend = ThreePassReflectionBackend { calls: std::sync::Mutex::new(Vec::new()) };
        let mut patcher = TransactionalAstPatcher::default();
        let mut cfg = SlotFillConfig::default();
        cfg.temperature = 0.0;
        let outcome = execute_slot_with_micro_repair_checked_with_mode(
            &backend,
            &mut patcher,
            &dir,
            &skel,
            &slot,
            "",
            2,
            &cfg,
            0.25,
            None,
            ExecutionMode::Interactive,
        )
        .unwrap();
        assert!(!outcome.passed_locally);
        assert_eq!(outcome.attempts.len(), 2, "interactive mode must stop after duplicate on pass 1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
