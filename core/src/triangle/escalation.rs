//! Single-slot escalation (~150-400 tokens) to `CloudWorker` (or `Orchestrator`).
//! Never re-sends full files or the whole project — escalates ONLY the broken function slot.

use crate::triangle::ast_patch::{PatchOutcome, TransactionalAstPatcher};
use crate::triangle::backend::LtpInferenceBackend;
use crate::triangle::repair::run_slot_test_with_check;
use crate::triangle::roles::TriangleRole;
use crate::triangle::slots::{fill_slot_with_attempt, ModuleSkeleton, SlotFillConfig, SlotSpec};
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
    pub fixed_code: Option<String>,
    pub prompt: String,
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
    escalate_single_slot_with_check(
        backend,
        patcher,
        work_root,
        skeleton,
        slot,
        one_hop_context,
        traceback,
        preferred_role,
        base_cfg,
        None,
    )
}

/// Escalates ONLY the single broken `slot`, using optional `external_check_cmd` for `pytest -k` verification.
#[allow(clippy::too_many_arguments)]
pub fn escalate_single_slot_with_check(
    backend: &dyn LtpInferenceBackend,
    patcher: &mut TransactionalAstPatcher,
    work_root: &Path,
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    traceback: &str,
    preferred_role: TriangleRole,
    base_cfg: &SlotFillConfig,
    external_check_cmd: Option<&str>,
) -> Result<EscalationOutcome, String> {
    escalate_single_slot_with_context(
        backend,
        patcher,
        work_root,
        skeleton,
        slot,
        one_hop_context,
        traceback,
        None,
        preferred_role,
        base_cfg,
        external_check_cmd,
    )
}

/// Escalates ONLY the single broken `slot` while forwarding `previous_code` so the cloud worker
/// can surgically fix edge cases instead of rewriting from scratch.
#[allow(clippy::too_many_arguments)]
pub fn escalate_single_slot_with_context(
    backend: &dyn LtpInferenceBackend,
    patcher: &mut TransactionalAstPatcher,
    work_root: &Path,
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    traceback: &str,
    previous_code: Option<&str>,
    preferred_role: TriangleRole,
    base_cfg: &SlotFillConfig,
    external_check_cmd: Option<&str>,
) -> Result<EscalationOutcome, String> {
    let mut cfg = base_cfg.clone();
    cfg.temperature = 0.1;
    if !backend.role_is_local(preferred_role) {
        cfg.slot_budget_tokens = cfg.slot_budget_tokens.max(1024);
    }
    let compact_tb = crate::triangle::slots::compact_traceback(traceback, 900);

    let (fill, effective_role) = match fill_slot_with_attempt(
        backend,
        preferred_role,
        SYSTEM_SINGLE_SLOT_CLOUD,
        skeleton,
        slot,
        one_hop_context,
        Some(&compact_tb),
        previous_code,
        &cfg,
    ) {
        Ok(f) => (f, preferred_role),
        Err(first_err) if preferred_role != TriangleRole::Orchestrator => {
            let mut orch_cfg = cfg.clone();
            orch_cfg.slot_budget_tokens = orch_cfg.slot_budget_tokens.max(2048);
            let f = fill_slot_with_attempt(
                backend,
                TriangleRole::Orchestrator,
                SYSTEM_SINGLE_SLOT_CLOUD,
                skeleton,
                slot,
                one_hop_context,
                Some(&format!("{compact_tb}\n\nPrevious worker error: {first_err}")),
                previous_code,
                &orch_cfg,
            )?;
            (f, TriangleRole::Orchestrator)
        }
        Err(e) => return Err(e),
    };

    match patcher.patch_slot(work_root, &skeleton.file_path, slot, &fill.code)? {
        PatchOutcome::SyntaxError { error, .. } => {
            if effective_role != TriangleRole::Orchestrator {
                let mut orch_cfg = cfg.clone();
                orch_cfg.slot_budget_tokens = orch_cfg.slot_budget_tokens.max(2048);
                let compact_syn = crate::triangle::slots::compact_traceback(&error, 500);
                let orch_fill = fill_slot_with_attempt(
                    backend,
                    TriangleRole::Orchestrator,
                    SYSTEM_SINGLE_SLOT_CLOUD,
                    skeleton,
                    slot,
                    one_hop_context,
                    Some(&format!(
                        "{compact_tb}\n\nPrevious CloudWorker patch produced a syntax error: {compact_syn}"
                    )),
                    Some(&fill.code),
                    &orch_cfg,
                )?;
                let total_in = fill.total_in_tokens + orch_fill.total_in_tokens;
                let total_out = fill.total_out_tokens + orch_fill.total_out_tokens;
                let total_lat = fill.total_latency_ms + orch_fill.total_latency_ms;
                let total_cont = fill.continuations_used.saturating_add(orch_fill.continuations_used);
                return match patcher.patch_slot(work_root, &skeleton.file_path, slot, &orch_fill.code)? {
                    PatchOutcome::SyntaxError { error: e2, .. } => Ok(EscalationOutcome {
                        test_passed: false,
                        output: e2,
                        role_used: TriangleRole::Orchestrator,
                        in_tokens: total_in,
                        out_tokens: total_out,
                        latency_ms: total_lat,
                        continuations_used: total_cont,
                        fixed_code: None,
                        prompt: orch_fill.prompt,
                    }),
                    PatchOutcome::Applied { .. } => {
                        let test_res = run_slot_test_with_check(
                            work_root,
                            &skeleton.file_path,
                            slot,
                            external_check_cmd,
                        );
                        Ok(EscalationOutcome {
                            test_passed: test_res.passed,
                            output: test_res.output,
                            role_used: TriangleRole::Orchestrator,
                            in_tokens: total_in,
                            out_tokens: total_out,
                            latency_ms: total_lat,
                            continuations_used: total_cont,
                            fixed_code: Some(orch_fill.code),
                            prompt: orch_fill.prompt,
                        })
                    }
                };
            }
            Ok(EscalationOutcome {
                test_passed: false,
                output: error,
                role_used: effective_role,
                in_tokens: fill.total_in_tokens,
                out_tokens: fill.total_out_tokens,
                latency_ms: fill.total_latency_ms,
                continuations_used: fill.continuations_used,
                fixed_code: None,
                prompt: fill.prompt,
            })
        }
        PatchOutcome::Applied { .. } => {
            let test_res = run_slot_test_with_check(
                work_root,
                &skeleton.file_path,
                slot,
                external_check_cmd,
            );
            if !test_res.passed && effective_role != TriangleRole::Orchestrator {
                let mut orch_cfg = cfg.clone();
                orch_cfg.slot_budget_tokens = orch_cfg.slot_budget_tokens.max(2048);
                let compact_sem = crate::triangle::slots::compact_traceback(&test_res.output, 700);
                let orch_fill = fill_slot_with_attempt(
                    backend,
                    TriangleRole::Orchestrator,
                    SYSTEM_SINGLE_SLOT_CLOUD,
                    skeleton,
                    slot,
                    one_hop_context,
                    Some(&format!(
                        "{compact_tb}\n\nPrevious {} patch failed slot tests:\n{compact_sem}",
                        effective_role.as_str()
                    )),
                    Some(&fill.code),
                    &orch_cfg,
                )?;
                let total_in = fill.total_in_tokens + orch_fill.total_in_tokens;
                let total_out = fill.total_out_tokens + orch_fill.total_out_tokens;
                let total_lat = fill.total_latency_ms + orch_fill.total_latency_ms;
                let total_cont = fill
                    .continuations_used
                    .saturating_add(orch_fill.continuations_used);
                return match patcher.patch_slot(work_root, &skeleton.file_path, slot, &orch_fill.code)? {
                    PatchOutcome::SyntaxError { error: e2, .. } => Ok(EscalationOutcome {
                        test_passed: false,
                        output: e2,
                        role_used: TriangleRole::Orchestrator,
                        in_tokens: total_in,
                        out_tokens: total_out,
                        latency_ms: total_lat,
                        continuations_used: total_cont,
                        fixed_code: None,
                        prompt: orch_fill.prompt,
                    }),
                    PatchOutcome::Applied { .. } => {
                        let orch_test = run_slot_test_with_check(
                            work_root,
                            &skeleton.file_path,
                            slot,
                            external_check_cmd,
                        );
                        Ok(EscalationOutcome {
                            test_passed: orch_test.passed,
                            output: orch_test.output,
                            role_used: TriangleRole::Orchestrator,
                            in_tokens: total_in,
                            out_tokens: total_out,
                            latency_ms: total_lat,
                            continuations_used: total_cont,
                            fixed_code: Some(orch_fill.code),
                            prompt: orch_fill.prompt,
                        })
                    }
                };
            }
            Ok(EscalationOutcome {
                test_passed: test_res.passed,
                output: test_res.output,
                role_used: effective_role,
                in_tokens: fill.total_in_tokens,
                out_tokens: fill.total_out_tokens,
                latency_ms: fill.total_latency_ms,
                continuations_used: fill.continuations_used,
                fixed_code: Some(fill.code),
                prompt: fill.prompt,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triangle::backend::{CompletionRequest, CompletionResponse};
    use crate::triangle::slots::language_fence;
    use std::sync::Mutex;

    struct EscalationFakeBackend {
        local: bool,
        reply: String,
        seen_budgets: Mutex<Vec<u32>>,
    }

    impl LtpInferenceBackend for EscalationFakeBackend {
        fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
            self.seen_budgets.lock().unwrap().push(req.max_tokens);
            Ok(CompletionResponse {
                text: self.reply.clone(),
                finish_reason: "stop".into(),
                in_tokens: 42,
                out_tokens: 18,
                latency_ms: 5,
                is_local: self.local,
            })
        }

        fn role_is_local(&self, _role: TriangleRole) -> bool {
            self.local
        }
    }

    #[test]
    fn single_slot_cloud_escalation_upgrades_budget_and_passes_slot_test() {
        let dir = std::env::temp_dir().join(format!("penelope-tri-esc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let skeleton_code = "function add(a, b) {\n    // TODO\n}\nmodule.exports = { add };\n";
        std::fs::write(dir.join("calc.js"), skeleton_code).unwrap();
        let slot = SlotSpec {
            slot_id: "s1".into(),
            file_path: "calc.js".into(),
            class_name: None,
            func_name: "add".into(),
            signature: "function add(a, b) {".into(),
            indent: String::new(),
            description: "add two numbers".into(),
            unit_test_code: "const { add } = require('./calc'); if (add(2, 3) !== 5) process.exit(1);".into(),
            ..Default::default()
        };
        let skel = ModuleSkeleton {
            file_path: "calc.js".into(),
            header_imports: String::new(),
            skeleton_code: skeleton_code.into(),
            slots: vec![slot.clone()],
            rules: String::new(),
            module_integration_test: String::new(),
        };
        let backend = EscalationFakeBackend {
            local: false,
            reply: format!("return a + b;\n}}\n```"),
            seen_budgets: Mutex::new(Vec::new()),
        };
        let _ = language_fence(&skel.file_path);
        let mut patcher = TransactionalAstPatcher::default();
        let res = escalate_single_slot(
            &backend,
            &mut patcher,
            &dir,
            &skel,
            &slot,
            "",
            "ReferenceError: bad",
            TriangleRole::CloudWorker,
            &SlotFillConfig::default(),
        )
        .unwrap();
        assert!(res.test_passed, "expected pass, got: {}", res.output);
        assert_eq!(res.role_used, TriangleRole::CloudWorker);
        assert_eq!(res.in_tokens, 42);
        assert!(backend.seen_budgets.lock().unwrap()[0] >= 1024);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cloud_worker_semantic_test_failure_falls_back_to_orchestrator() {
        struct SemanticFallbackBackend {
            seen_roles: Mutex<Vec<TriangleRole>>,
            seen_prompts: Mutex<Vec<String>>,
        }
        impl LtpInferenceBackend for SemanticFallbackBackend {
            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                self.seen_roles.lock().unwrap().push(req.role);
                let prompt = req.messages.last().map(|m| m.content.clone()).unwrap_or_default();
                self.seen_prompts.lock().unwrap().push(prompt);
                let text = match req.role {
                    TriangleRole::CloudWorker => "return a - b;\n}\n```".to_string(),
                    TriangleRole::Orchestrator => "return a + b;\n}\n```".to_string(),
                    _ => unreachable!(),
                };
                Ok(CompletionResponse {
                    text,
                    finish_reason: "stop".into(),
                    in_tokens: 30,
                    out_tokens: 12,
                    latency_ms: 4,
                    is_local: false,
                })
            }
            fn role_is_local(&self, _role: TriangleRole) -> bool {
                false
            }
        }

        let dir = std::env::temp_dir().join(format!("penelope-tri-sem-esc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let skeleton_code = "function add(a, b) {\n    // TODO\n}\nmodule.exports = { add };\n";
        std::fs::write(dir.join("calc.js"), skeleton_code).unwrap();
        let slot = SlotSpec {
            slot_id: "s1".into(),
            file_path: "calc.js".into(),
            class_name: None,
            func_name: "add".into(),
            signature: "function add(a, b) {".into(),
            indent: String::new(),
            description: "add two numbers".into(),
            unit_test_code: "const { add } = require('./calc'); if (add(2, 3) !== 5) process.exit(1);".into(),
            ..Default::default()
        };
        let skel = ModuleSkeleton {
            file_path: "calc.js".into(),
            header_imports: String::new(),
            skeleton_code: skeleton_code.into(),
            slots: vec![slot.clone()],
            rules: String::new(),
            module_integration_test: String::new(),
        };
        let backend = SemanticFallbackBackend {
            seen_roles: Mutex::new(Vec::new()),
            seen_prompts: Mutex::new(Vec::new()),
        };
        let mut patcher = TransactionalAstPatcher::default();
        let res = escalate_single_slot(
            &backend,
            &mut patcher,
            &dir,
            &skel,
            &slot,
            "",
            "initial failure",
            TriangleRole::CloudWorker,
            &SlotFillConfig::default(),
        )
        .unwrap();
        assert!(res.test_passed, "orchestrator fallback should pass: {}", res.output);
        assert_eq!(res.role_used, TriangleRole::Orchestrator);
        assert_eq!(res.in_tokens, 60);
        assert_eq!(*backend.seen_roles.lock().unwrap(), vec![TriangleRole::CloudWorker, TriangleRole::Orchestrator]);
        assert!(backend.seen_prompts.lock().unwrap()[1].contains("failed slot tests"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
