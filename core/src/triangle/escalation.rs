//! Single-slot escalation (~150-400 tokens) to `CloudWorker` (or `Orchestrator`).
//! Never re-sends full files or the whole project — escalates ONLY the broken function slot.

use crate::triangle::ast_patch::{PatchOutcome, TransactionalAstPatcher};
use crate::triangle::backend::LtpInferenceBackend;
use crate::triangle::repair::run_slot_test;
use crate::triangle::roles::TriangleRole;
use crate::triangle::slots::{fill_slot, ModuleSkeleton, SlotFillConfig, SlotSpec};
use std::path::Path;

pub const SYSTEM_SINGLE_SLOT_CLOUD: &str = "You are a senior Cloud Escalation Engineer fixing ONE isolated function slot. \
Return ONLY the compact corrected function body with exact logic. Never output prose or unrelated functions.";

#[derive(Debug, Clone)]
pub struct EscalationOutcome {
    pub test_passed: bool,
    pub output: String,
    pub role_used: TriangleRole,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub latency_ms: u64,
    pub continuations_used: u8,
}

/// Escalates ONLY the single broken `slot` (~150-400 tokens) to `CloudWorker` / `Orchestrator`.
#[allow(clippy::too_many_arguments)]
pub fn escalate_single_slot(
    backend: &dyn LtpInferenceBackend,
    patcher: &mut TransactionalAstPatcher,
    work_root: &Path,
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    traceback: &str,
    preferred_role: TriangleRole,
    base_cfg: &SlotFillConfig,
) -> Result<EscalationOutcome, String> {
    let mut cfg = base_cfg.clone();
    cfg.temperature = 0.1;
    if !backend.role_is_local(preferred_role) {
        cfg.slot_budget_tokens = cfg.slot_budget_tokens.max(1024);
    }

    let fill = fill_slot(
        backend,
        preferred_role,
        SYSTEM_SINGLE_SLOT_CLOUD,
        skeleton,
        slot,
        one_hop_context,
        Some(traceback),
        &cfg,
    )?;

    match patcher.patch_slot(work_root, &skeleton.file_path, slot, &fill.code)? {
        PatchOutcome::SyntaxError { error, .. } => Ok(EscalationOutcome {
            test_passed: false,
            output: error,
            role_used: preferred_role,
            in_tokens: fill.total_in_tokens,
            out_tokens: fill.total_out_tokens,
            latency_ms: fill.total_latency_ms,
            continuations_used: fill.continuations_used,
        }),
        PatchOutcome::Applied { .. } => {
            let test_res = run_slot_test(work_root, &skeleton.file_path, slot);
            Ok(EscalationOutcome {
                test_passed: test_res.passed,
                output: test_res.output,
                role_used: preferred_role,
                in_tokens: fill.total_in_tokens,
                out_tokens: fill.total_out_tokens,
                latency_ms: fill.total_latency_ms,
                continuations_used: fill.continuations_used,
            })
        }
    }
}
