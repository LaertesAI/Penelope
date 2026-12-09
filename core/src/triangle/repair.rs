//! Isolated slot verification (`run_slot_test` via `Nostos` tool runner) and
//! bounded Max-1 local micro-repair (`temperature = 0.35`) on `Telemach`.

use crate::triangle::ast_patch::{validate_syntax_file, PatchOutcome, TransactionalAstPatcher};
use crate::triangle::backend::LtpInferenceBackend;
use crate::triangle::roles::TriangleRole;
use crate::triangle::slots::{
    fill_slot, ModuleSkeleton, SlotFillConfig, SlotSpec, SYSTEM_SLOT_SURGEON,
};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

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
}

#[derive(Debug, Clone)]
pub struct SlotLocalOutcome {
    pub passed_locally: bool,
    pub micro_repaired: bool,
    pub last_error: Option<String>,
    pub attempts: Vec<SlotAttemptTelemetry>,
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

/// Runs a Python test snippet against `work_root` with `PYTHONPATH=work_root`, automatically
/// importing public symbols from `rel_path` unless `test_snippet` already imports them or defines
/// its own setup.
pub fn execute_python_test(
    work_root: &Path,
    rel_path: &str,
    test_snippet: &str,
) -> TestExecResult {
    let started = Instant::now();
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

    let mod_prefix = python_module_import_prefix(rel_path);
    let script = format!("{mod_prefix}\n{trimmed}\n");
    let mut cmd = Command::new("python3");
    cmd.arg("-B")
        .arg("-")
        .current_dir(work_root)
        .env("PYTHONPATH", work_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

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
    let out = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            return TestExecResult {
                passed: false,
                output: format!("python3 test runner wait error: {e}"),
                duration_ms: started.elapsed().as_millis() as u64,
            }
        }
    };
    let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    let clipped: String = combined.trim().chars().take(1800).collect();
    TestExecResult {
        passed: out.status.success(),
        output: if clipped.is_empty() {
            if out.status.success() {
                "slot test passed".into()
            } else {
                format!("slot test exited with {:?}", out.status.code())
            }
        } else {
            clipped
        },
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

/// Runs the isolated unit test for a single slot (`Nostos` pure tool execution, zero LLM reasoning).
pub fn run_slot_test(work_root: &Path, rel_path: &str, slot: &SlotSpec) -> TestExecResult {
    execute_python_test(work_root, rel_path, &slot.unit_test_code)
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
    let mut attempts = Vec::new();
    let mut last_error: Option<String> = None;
    let total_local_passes = 1usize + usize::from(max_local_retries);

    for pass in 0..total_local_passes {
        let mut cfg = base_cfg.clone();
        if pass > 0 {
            cfg.temperature = micro_repair_temp;
        }
        let fill = match fill_slot(
            backend,
            TriangleRole::Telemach,
            SYSTEM_SLOT_SURGEON,
            skeleton,
            slot,
            one_hop_context,
            last_error.as_deref(),
            &cfg,
        ) {
            Ok(f) => f,
            Err(e) => {
                last_error = Some(e);
                continue;
            }
        };
        attempts.push(SlotAttemptTelemetry {
            role: TriangleRole::Telemach,
            in_tokens: fill.total_in_tokens,
            out_tokens: fill.total_out_tokens,
            latency_ms: fill.total_latency_ms,
            continuations_used: fill.continuations_used,
        });

        match patcher.patch_slot(work_root, &skeleton.file_path, slot, &fill.code)? {
            PatchOutcome::SyntaxError { error, .. } => {
                last_error = Some(error);
            }
            PatchOutcome::Applied { .. } => {
                let test_res = run_slot_test(work_root, &skeleton.file_path, slot);
                if test_res.passed {
                    return Ok(SlotLocalOutcome {
                        passed_locally: true,
                        micro_repaired: pass > 0,
                        last_error: None,
                        attempts,
                    });
                }
                last_error = Some(test_res.output);
            }
        }
    }

    Ok(SlotLocalOutcome {
        passed_locally: false,
        micro_repaired: false,
        last_error,
        attempts,
    })
}
