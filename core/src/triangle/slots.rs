//! Header-aware function-level slot-filling with assistant code prefill,
//! stop-sequence bounding, No-Fluff compactness, and seamless `finish_reason == "length"`
//! auto-continuation (0 truncations).

use crate::triangle::backend::{ChatMessage, CompletionRequest, LtpInferenceBackend};
use crate::triangle::roles::TriangleRole;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotSpec {
    pub slot_id: String,
    pub file_path: String,
    #[serde(default)]
    pub class_name: Option<String>,
    pub func_name: String,
    /// Exact function/method signature line without trailing body (e.g. `def add(self, a: int, b: int) -> int:`).
    pub signature: String,
    #[serde(default)]
    pub indent: String,
    #[serde(default)]
    pub description: String,
    /// Self-contained isolated test snippet verifying this single slot.
    #[serde(default)]
    pub unit_test_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleSkeleton {
    pub file_path: String,
    #[serde(default)]
    pub header_imports: String,
    pub skeleton_code: String,
    pub slots: Vec<SlotSpec>,
    #[serde(default)]
    pub module_integration_test: String,
}

#[derive(Debug, Clone)]
pub struct SlotFillConfig {
    pub include_file_header: bool,
    pub slot_budget_tokens: u32,
    pub max_continuations: u8,
    pub temperature: f32,
}

impl Default for SlotFillConfig {
    fn default() -> Self {
        Self {
            include_file_header: true,
            slot_budget_tokens: 360,
            max_continuations: 1,
            temperature: 0.15,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotFillResult {
    pub code: String,
    pub raw_completion: String,
    pub continuations_used: u8,
    pub truncated: bool,
    pub total_in_tokens: u64,
    pub total_out_tokens: u64,
    pub total_latency_ms: u64,
    pub is_local: bool,
}

pub const SYSTEM_SLOT_SURGEON: &str = "You are Telemach, a compact local code surgeon. \
Implement ONLY the requested function body. Compact production code only: no docstrings, \
no comments, no markdown prose, no re-printing imports or other functions.";

pub fn language_fence(file_path: &str) -> &'static str {
    let low = file_path.to_ascii_lowercase();
    if low.ends_with(".rs") {
        "rust"
    } else if low.ends_with(".ts") || low.ends_with(".tsx") {
        "typescript"
    } else if low.ends_with(".js") || low.ends_with(".jsx") {
        "javascript"
    } else {
        "python"
    }
}

/// Builds the exact assistant code-prefill opening with fence + indent + signature.
pub fn build_slot_prefill(slot: &SlotSpec, fence: &str) -> String {
    let sig = slot.signature.trim();
    format!("```{fence}\n{}{sig}\n", slot.indent)
}

fn extract_class_header_context(skeleton_code: &str, class_name: &str) -> String {
    let lines: Vec<&str> = skeleton_code.lines().collect();
    let needle = format!("class {class_name}");
    let Some(start) = lines.iter().position(|l| {
        let t = l.trim_start();
        t.starts_with(&needle)
            && t[needle.len()..]
                .chars()
                .next()
                .map(|c| c == ':' || c == '(' || c == ' ')
                .unwrap_or(true)
    }) else {
        return String::new();
    };
    let mut out = Vec::new();
    let mut in_init = false;
    for line in &lines[start..] {
        let t = line.trim_start();
        if !out.is_empty() && (t.starts_with("def ") || t.starts_with("async def ")) {
            if !in_init && (t.starts_with("def __init__(") || t.starts_with("async def __init__(")) {
                in_init = true;
            } else {
                break;
            }
        }
        out.push(*line);
        if out.len() >= 18 {
            break;
        }
    }
    out.join("\n").trim_end().to_string()
}

pub fn build_slot_prompt(
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    repair_error: Option<&str>,
    cfg: &SlotFillConfig,
) -> String {
    let mut parts = Vec::new();
    if !one_hop_context.trim().is_empty() {
        parts.push(format!("1-Hop Dependencies:\n{}", one_hop_context.trim()));
    }
    if cfg.include_file_header && !skeleton.header_imports.trim().is_empty() {
        parts.push(format!("File Header & Imports:\n{}", skeleton.header_imports.trim()));
    }
    if let Some(cls) = slot.class_name.as_deref().filter(|c| !c.trim().is_empty()) {
        let cls_hdr = extract_class_header_context(&skeleton.skeleton_code, cls.trim());
        if !cls_hdr.is_empty() {
            parts.push(format!("Class Context:\n{cls_hdr}"));
        }
        if slot.func_name != "__init__" {
            if let Some(init_slot) = skeleton.slots.iter().find(|s| s.class_name.as_deref() == Some(cls.trim()) && s.func_name == "__init__") {
                if !init_slot.description.trim().is_empty() {
                    parts.push(format!("Class State ({cls}.__init__): {}", init_slot.description.trim()));
                }
            }
        }
    }
    let scope = match &slot.class_name {
        Some(cls) if !cls.trim().is_empty() => format!("class {cls} in {}", slot.file_path),
        _ => slot.file_path.clone(),
    };
    parts.push(format!(
        "Target: {scope}\nSlot: {}\nSpec: {}\nRules: Compact production code only. No docstrings or prose. Complete ONLY the body of `{}`.",
        slot.slot_id,
        if slot.description.trim().is_empty() {
            slot.signature.as_str()
        } else {
            slot.description.as_str()
        },
        slot.signature.trim()
    ));
    if let Some(err) = repair_error.filter(|e| !e.trim().is_empty()) {
        let clipped: String = err.chars().take(1200).collect();
        parts.push(format!("Previous Failure / Traceback:\n{clipped}"));
    }
    parts.join("\n\n")
}

/// Strips closing fences, surrounding prose, and duplicate signatures while normalizing
/// indentation cleanly inside `slot`.
pub fn normalize_slot_code(slot: &SlotSpec, raw_body: &str) -> String {
    let fence = language_fence(&slot.file_path);
    let mut s = raw_body.trim_end();
    // If the completion contains an explicit code fence anywhere (e.g. remote OpenAI reply),
    // extract ONLY the fenced body.
    if let Some(idx) = s.find(&format!("```{fence}")) {
        let after = &s[idx + 3 + fence.len()..];
        let after = after.strip_prefix('\n').unwrap_or(after);
        s = after.split("```").next().unwrap_or(after).trim_end();
    } else if let Some(idx) = s.find("```") {
        // Distinguish between trailing close fence vs opening fence
        let before = s[..idx].trim();
        let after = &s[idx + 3..];
        if before.is_empty() {
            let after = after.strip_prefix('\n').unwrap_or(after);
            s = after.split("```").next().unwrap_or(after).trim_end();
        } else {
            s = before;
        }
    }

    let mut cleaned = s.trim_start_matches('\n').to_string();

    // Strip any echoed `def <func_name>(...) -> ...:` header line (even if return type spacing varies)
    let sig_trimmed = slot.signature.trim();
    if let Some(rest) = cleaned.trim_start().strip_prefix(sig_trimmed) {
        cleaned = rest.trim_start_matches('\n').to_string();
    } else {
        let fn_pat_sync = format!("def {}(", slot.func_name);
        let fn_pat_async = format!("async def {}(", slot.func_name);
        let raw_lines: Vec<&str> = cleaned.lines().collect();
        if let Some(pos) = raw_lines.iter().position(|l| {
            let t = l.trim_start();
            t.starts_with(&fn_pat_sync) || t.starts_with(&fn_pat_async)
        }) {
            let def_ind = raw_lines[pos].len().saturating_sub(raw_lines[pos].trim_start().len());
            let mut body_lines = Vec::new();
            for line in &raw_lines[pos + 1..] {
                let t = line.trim_start();
                if !t.is_empty() {
                    let ind = line.len().saturating_sub(t.len());
                    if ind <= def_ind
                        && (t.starts_with("def ")
                            || t.starts_with("async def ")
                            || t.starts_with("class ")
                            || t.starts_with('@'))
                    {
                        break;
                    }
                }
                body_lines.push(*line);
            }
            cleaned = body_lines.join("\n");
        }
    }

    let body_indent = format!("{}    ", slot.indent);
    let sig_line = format!("{}{sig_trimmed}", slot.indent);
    let lines: Vec<&str> = cleaned.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return format!("{sig_line}\n{body_indent}pass\n");
    }

    let mut indents: Vec<usize> = lines
        .iter()
        .map(|l| l.len().saturating_sub(l.trim_start().len()))
        .collect();

    // Recover line 0's leading indentation if an upstream `.trim()` stripped only the first line
    // while lines[1..] kept their full block indentation.
    if lines.len() >= 2 && indents[0] == 0 {
        if let Some(&min_rest) = indents[1..].iter().min() {
            if min_rest > 0 {
                let first_opens_block = lines[0].trim_end().ends_with(':');
                indents[0] = if first_opens_block && indents[1] == min_rest {
                    min_rest.saturating_sub(4)
                } else {
                    min_rest
                };
            }
        }
    }

    let min_indent = indents.iter().copied().min().unwrap_or(0);
    let mut out = String::new();
    out.push_str(&sig_line);
    out.push('\n');
    for (line, ind) in lines.iter().zip(indents.iter().copied()) {
        let rel = ind.saturating_sub(min_indent);
        out.push_str(&body_indent);
        for _ in 0..rel {
            out.push(' ');
        }
        out.push_str(line.trim_start());
        out.push('\n');
    }
    out
}

/// Executes single-function slot filling with header injection, assistant code-prefill,
/// and `finish_reason == "length"` auto-continuation.
pub fn fill_slot(
    backend: &dyn LtpInferenceBackend,
    role: TriangleRole,
    system: &str,
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    repair_error: Option<&str>,
    cfg: &SlotFillConfig,
) -> Result<SlotFillResult, String> {
    let fence = language_fence(&slot.file_path);
    let prefill = build_slot_prefill(slot, fence);
    let prompt = build_slot_prompt(skeleton, slot, one_hop_context, repair_error, cfg);
    let stops = vec!["\n```".to_string()];

    let mut raw_acc = String::new();
    let mut in_tok_sum = 0u64;
    let mut out_tok_sum = 0u64;
    let mut lat_sum = 0u64;
    let mut continuations_used = 0u8;

    let mut resp = backend.complete(&CompletionRequest {
        role,
        system: system.to_string(),
        messages: vec![ChatMessage::user(prompt.clone())],
        assistant_prefill: Some(prefill.clone()),
        stop: stops.clone(),
        max_tokens: cfg.slot_budget_tokens,
        temperature: cfg.temperature,
    })?;
    in_tok_sum += resp.in_tokens;
    out_tok_sum += resp.out_tokens;
    lat_sum += resp.latency_ms;
    raw_acc.push_str(&resp.text);
    let is_local = resp.is_local;

    while resp.finish_reason == "length" && continuations_used < cfg.max_continuations {
        continuations_used += 1;
        let cont_prefill = format!("{prefill}{raw_acc}");
        resp = backend.complete(&CompletionRequest {
            role,
            system: system.to_string(),
            messages: vec![ChatMessage::user(prompt.clone())],
            assistant_prefill: Some(cont_prefill),
            stop: stops.clone(),
            max_tokens: cfg.slot_budget_tokens,
            temperature: cfg.temperature,
        })?;
        in_tok_sum += resp.in_tokens;
        out_tok_sum += resp.out_tokens;
        lat_sum += resp.latency_ms;
        raw_acc.push_str(&resp.text);
    }

    if raw_acc.trim().is_empty() {
        return Err("inference backend returned empty slot completion".into());
    }
    let truncated = resp.finish_reason == "length";
    let code = normalize_slot_code(slot, &raw_acc);

    Ok(SlotFillResult {
        code,
        raw_completion: raw_acc,
        continuations_used,
        truncated,
        total_in_tokens: in_tok_sum,
        total_out_tokens: out_tok_sum,
        total_latency_ms: lat_sum,
        is_local,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triangle::backend::CompletionResponse;
    use std::sync::Mutex;

    struct AutoContinueFakeBackend {
        calls: Mutex<Vec<CompletionRequest>>,
    }

    impl LtpInferenceBackend for AutoContinueFakeBackend {
        fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
            let mut g = self.calls.lock().unwrap();
            g.push(req.clone());
            let idx = g.len();
            if idx == 1 {
                Ok(CompletionResponse {
                    text: "    total = a + b\n    if total ".into(),
                    finish_reason: "length".into(),
                    in_tokens: 180,
                    out_tokens: 360,
                    latency_ms: 42,
                    is_local: true,
                })
            } else {
                Ok(CompletionResponse {
                    text: "< 0:\n        return 0\n    return total\n```".into(),
                    finish_reason: "stop".into(),
                    in_tokens: 210,
                    out_tokens: 22,
                    latency_ms: 19,
                    is_local: true,
                })
            }
        }
    }

    #[test]
    fn prefill_and_auto_continuation_produces_zero_truncations() {
        let skel = ModuleSkeleton {
            file_path: "calc.py".into(),
            header_imports: "from datetime import datetime\n".into(),
            skeleton_code: "from datetime import datetime\n\ndef clamp_add(a: int, b: int) -> int:\n    pass\n".into(),
            slots: vec![SlotSpec {
                slot_id: "calc.py::clamp_add".into(),
                file_path: "calc.py".into(),
                class_name: None,
                func_name: "clamp_add".into(),
                signature: "def clamp_add(a: int, b: int) -> int:".into(),
                indent: "".into(),
                description: "sum a and b clamped at 0".into(),
                unit_test_code: "assert clamp_add(-5, 2) == 0".into(),
            }],
            module_integration_test: "".into(),
        };

        let backend = AutoContinueFakeBackend {
            calls: Mutex::new(Vec::new()),
        };
        let res = fill_slot(
            &backend,
            TriangleRole::Telemach,
            SYSTEM_SLOT_SURGEON,
            &skel,
            &skel.slots[0],
            "",
            None,
            &SlotFillConfig::default(),
        )
        .unwrap();

        assert_eq!(res.continuations_used, 1);
        assert!(!res.truncated, "continuation must clear truncation");
        assert!(res.code.contains("def clamp_add(a: int, b: int) -> int:"));
        assert!(res.code.contains("    total = a + b"));
        assert!(res.code.contains("    if total < 0:"));
        assert!(res.code.contains("    return total"));

        let calls = backend.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].messages[0].content.contains("from datetime import datetime"));
        assert_eq!(calls[0].assistant_prefill.as_deref(), Some("```python\ndef clamp_add(a: int, b: int) -> int:\n"));
        assert_eq!(calls[0].stop, vec!["\n```".to_string()]);
        assert!(calls[1]
            .assistant_prefill
            .as_deref()
            .unwrap()
            .contains("    total = a + b\n    if total "));
    }

    #[test]
    fn normalize_slot_code_recovers_trimmed_first_line_indentation() {
        let slot = SlotSpec {
            slot_id: "storage.py::TaskStore.add".into(),
            file_path: "storage.py".into(),
            class_name: Some("TaskStore".into()),
            func_name: "add".into(),
            signature: "def add(self, title: str) -> Task:".into(),
            indent: "    ".into(),
            description: "add task".into(),
            unit_test_code: "".into(),
        };

        // Case 1: flat 3-line body whose first line had 8 spaces stripped by `.trim()`
        let flat_trimmed = "tid = len(self._tasks) + 1\n        task = Task(id=tid, title=title)\n        self._tasks[tid] = task\n        return task\n```";
        let out_flat = normalize_slot_code(&slot, flat_trimmed);
        assert_eq!(
            out_flat,
            "    def add(self, title: str) -> Task:\n        tid = len(self._tasks) + 1\n        task = Task(id=tid, title=title)\n        self._tasks[tid] = task\n        return task\n"
        );

        // Case 2: `if:` block with nested body and dedent back to `min_rest - 4`
        let block_trimmed = "if not title:\n            raise ValueError('empty')\n        return Task(id=1, title=title)\n```";
        let out_block = normalize_slot_code(&slot, block_trimmed);
        assert_eq!(
            out_block,
            "    def add(self, title: str) -> Task:\n        if not title:\n            raise ValueError('empty')\n        return Task(id=1, title=title)\n"
        );
    }
}
