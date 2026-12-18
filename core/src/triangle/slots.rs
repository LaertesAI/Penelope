//! Header-aware function-level slot-filling with assistant code prefill,
//! stop-sequence bounding, No-Fluff compactness, and seamless `finish_reason == "length"`
//! auto-continuation (0 truncations).

use crate::triangle::backend::{ChatMessage, CompletionRequest, LtpInferenceBackend};
use crate::triangle::roles::TriangleRole;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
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
    /// Local test assertions extracted directly from the workspace external test suite (0 cloud tokens).
    #[serde(default)]
    pub external_test_context: String,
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
    /// The sentences of the task that bind this module, in the task's words. Every slot prompt of the module carries them,
    /// so the worker sees the formats, error types and edge cases that a short slot description leaves out.
    #[serde(default)]
    pub rules: String,
}

#[derive(Debug, Clone)]
pub struct SlotFillConfig {
    pub include_file_header: bool,
    pub slot_budget_tokens: u32,
    pub max_continuations: u8,
    pub temperature: f32,
    pub latent_plug_id: Option<String>,
}

impl Default for SlotFillConfig {
    fn default() -> Self {
        Self {
            include_file_header: true,
            slot_budget_tokens: 360,
            max_continuations: 2,
            temperature: 0.15,
            latent_plug_id: None,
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
    #[serde(default)]
    pub prompt: String,
}

pub const SYSTEM_SLOT_SURGEON: &str = "You are Telemach, a compact local code surgeon. \
Implement ONLY the requested function body. Compact production code only: no docstrings, \
no comments, no markdown prose, no re-printing imports or other functions. Call existing module \
constants and sibling functions directly, and satisfy every edge case, case-normalization, \
clamping, rounding, and return key in Verification Contract.";

pub fn language_fence(file_path: &str) -> &'static str {
    let low = file_path.trim().to_ascii_lowercase();
    if low.ends_with(".rs") || low == "rust" || low == "rs" {
        "rust"
    } else if low.ends_with(".ts")
        || low.ends_with(".tsx")
        || low.ends_with(".mts")
        || low.ends_with(".cts")
        || low == "typescript"
        || low == "ts"
        || low == "tsx"
    {
        "typescript"
    } else if low.ends_with(".js")
        || low.ends_with(".jsx")
        || low.ends_with(".mjs")
        || low.ends_with(".cjs")
        || low == "javascript"
        || low == "js"
        || low == "jsx"
    {
        "javascript"
    } else if low.ends_with(".java") || low == "java" {
        "java"
    } else if low.ends_with(".go") || low == "go" || low == "golang" {
        "go"
    } else if low.ends_with(".kt") || low.ends_with(".kts") || low == "kotlin" || low == "kt" {
        "kotlin"
    } else {
        "python"
    }
}

pub fn is_brace_lang(fence: &str) -> bool {
    matches!(fence, "rust" | "typescript" | "javascript" | "java" | "go" | "kotlin")
}

fn strip_think_blocks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<think>") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + "<think>".len()..];
        if let Some(end) = after_open.find("</think>") {
            rest = &after_open[end + "</think>".len()..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

/// Canonicalizes `slot.signature` so Python signatures always include `def ` / `async def `
/// and a trailing `:`, preventing `ast.parse` syntax rollbacks when plans omit `def `.
pub fn canonical_slot_signature(slot: &SlotSpec, fence: &str) -> String {
    let raw = slot.signature.trim();
    if raw.is_empty() || is_brace_lang(fence) {
        return raw.to_string();
    }
    let mut sig = if raw.starts_with("def ") || raw.starts_with("async def ") {
        raw.to_string()
    } else {
        format!("def {raw}")
    };
    if !sig.ends_with(':') {
        sig.push(':');
    }
    sig
}

/// Builds the exact assistant code-prefill opening with fence + indent + signature.
pub fn build_slot_prefill(slot: &SlotSpec, fence: &str) -> String {
    let mut sig = canonical_slot_signature(slot, fence);
    if is_brace_lang(fence) {
        if !sig.ends_with('{') {
            sig.push_str(" {");
        }
    } else if !sig.is_empty() && !sig.ends_with(':') {
        sig.push(':');
    }
    format!("```{fence}\n{}{sig}\n", slot.indent)
}

fn extract_class_header_context(skeleton_code: &str, class_name: &str) -> String {
    let lines: Vec<&str> = skeleton_code.lines().collect();
    let markers = [
        format!("class {class_name}"),
        format!("public class {class_name}"),
        format!("export class {class_name}"),
        format!("export default class {class_name}"),
        format!("abstract class {class_name}"),
        format!("data class {class_name}"),
        format!("sealed class {class_name}"),
        format!("interface {class_name}"),
        format!("public interface {class_name}"),
        format!("struct {class_name}"),
        format!("pub struct {class_name}"),
        format!("impl {class_name}"),
    ];
    let Some(start) = lines.iter().position(|l| {
        let t = l.trim_start();
        markers.iter().any(|m| {
            t.starts_with(m.as_str())
                && t[m.len()..]
                    .chars()
                    .next()
                    .map(|c| matches!(c, ':' | '(' | '{' | '<' | ' '))
                    .unwrap_or(true)
        }) || (t.starts_with("impl") && t.contains(class_name) && t.contains('{'))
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
        } else if !out.is_empty()
            && (t.starts_with("fn ")
                || t.starts_with("pub fn ")
                || t.starts_with("async fn ")
                || t.starts_with("pub async fn ")
                || t.starts_with("fun ")
                || ((t.starts_with("public ") || t.starts_with("private ") || t.starts_with("protected "))
                    && t.contains('(')
                    && (t.contains('{') || t.ends_with(')'))))
        {
            break;
        }
        out.push(*line);
        if out.len() >= 18 {
            break;
        }
    }
    out.join("\n").trim_end().to_string()
}

fn extract_module_declarations(skeleton: &ModuleSkeleton, max_chars: usize) -> String {
    let mut decls = Vec::new();
    for line in skeleton.skeleton_code.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        // Stop once functions, classes, or tests begin
        if trimmed.starts_with("def ")
            || trimmed.starts_with("async def ")
            || trimmed.starts_with("class ")
            || trimmed.starts_with("fn ")
            || trimmed.starts_with("pub fn ")
            || trimmed.starts_with("async fn ")
            || trimmed.starts_with("function ")
            || trimmed.starts_with("export function ")
        {
            break;
        }
        if !line.starts_with(char::is_whitespace) && !skeleton.header_imports.contains(trimmed) {
            decls.push(line);
        }
    }
    let joined = decls.join("\n").trim().to_string();
    if joined.chars().count() <= max_chars {
        joined
    } else {
        joined.chars().take(max_chars).collect()
    }
}

fn extract_sibling_signatures(skeleton: &ModuleSkeleton, current_slot: &SlotSpec, max_chars: usize) -> String {
    let mut lines = Vec::new();
    for s in &skeleton.slots {
        if s.slot_id == current_slot.slot_id {
            continue;
        }
        let sig = canonical_slot_signature(s, language_fence(&s.file_path));
        if sig.is_empty() {
            continue;
        }
        let label = match &s.class_name {
            Some(c) if !c.trim().is_empty() => format!("{}.{}", c.trim(), sig),
            _ => sig,
        };
        lines.push(label);
        if lines.len() >= 12 {
            break;
        }
    }
    let joined = lines.join("\n");
    if joined.chars().count() <= max_chars {
        joined
    } else {
        joined.chars().take(max_chars).collect()
    }
}

/// Compacts verbose test runner output (pytest/cargo banners) while preserving the **trailing**
/// error lines (`AssertionError`, `SyntaxError`, `TypeError`) up to `max_chars`.
pub fn compact_traceback(err: &str, max_chars: usize) -> String {
    let filtered: Vec<&str> = err
        .lines()
        .map(str::trim_end)
        .filter(|l| {
            let t = l.trim();
            !t.is_empty()
                && !t.starts_with("=== test session starts ===")
                && !t.starts_with("platform ")
                && !t.starts_with("cachedir:")
                && !t.starts_with("rootdir:")
                && !t.starts_with("configfile:")
                && !t.starts_with("plugins:")
                && !t.starts_with("collecting ...")
        })
        .collect();
    let cleaned = if filtered.is_empty() {
        err.trim().to_string()
    } else {
        filtered.join("\n")
    };
    if cleaned.chars().count() <= max_chars || max_chars == 0 {
        return cleaned;
    }
    // Keep the tail from a clean line boundary so assertion/traceback details are never truncated off.
    let mut kept = Vec::new();
    let mut count = 0usize;
    for line in cleaned.lines().rev() {
        let len = line.chars().count() + usize::from(!kept.is_empty());
        if count + len > max_chars && !kept.is_empty() {
            break;
        }
        kept.push(line);
        count += len;
    }
    if kept.is_empty() {
        return cleaned.chars().rev().take(max_chars).collect::<Vec<_>>().into_iter().rev().collect();
    }
    kept.reverse();
    format!("...\n{}", kept.join("\n"))
}

fn trim_continuation_overlap<'a>(accumulated: &str, next_chunk: &'a str) -> &'a str {
    let tail_line = accumulated.rsplit('\n').next().unwrap_or("");
    let tail = tail_line.trim();
    if tail.len() >= 4 && next_chunk.trim_start().starts_with(tail) {
        let leading_ws = next_chunk.len() - next_chunk.trim_start().len();
        return &next_chunk[leading_ws + tail.len()..];
    }
    next_chunk
}

/// Extracts the 1-4 highest-signal failing assertion / error lines across Python, Rust, JS/TS,
/// Go, and Java test logs so small local models immediately see the concrete mismatch.
pub fn extract_assertion_diagnosis(traceback: &str) -> Option<String> {
    let mut picked: Vec<String> = Vec::new();
    for raw in traceback.lines() {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        let low = t.to_ascii_lowercase();
        let is_signal = t.starts_with("> ")
            || raw.starts_with("E       ")
            || t.starts_with("AssertionError")
            || t.starts_with("SyntaxError")
            || t.starts_with("TypeError")
            || t.starts_with("AttributeError")
            || t.starts_with("KeyError")
            || t.starts_with("ValueError")
            || t.starts_with("NameError")
            || t.starts_with("left:")
            || t.starts_with("right:")
            || t.starts_with("Expected:")
            || t.starts_with("Received:")
            || (low.contains("assertion") && low.contains("failed"));
        if is_signal {
            let line = t.to_string();
            if !picked.contains(&line) {
                picked.push(line);
                if picked.len() >= 4 {
                    break;
                }
            }
        }
    }
    if picked.is_empty() {
        return None;
    }
    let joined = picked.join("\n");
    if joined.chars().count() <= 360 {
        Some(joined)
    } else {
        Some(joined.chars().take(360).collect())
    }
}

/// The characters of a module's task rules that go into one slot prompt. A small local worker keeps room for the code.
const RULES_CHARS: usize = 1500;

pub fn build_slot_prompt(
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    repair_error: Option<&str>,
    cfg: &SlotFillConfig,
) -> String {
    build_slot_prompt_with_attempt(skeleton, slot, one_hop_context, repair_error, None, cfg)
}

pub fn build_slot_prompt_with_attempt(
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    repair_error: Option<&str>,
    previous_code: Option<&str>,
    cfg: &SlotFillConfig,
) -> String {
    let fence = language_fence(&slot.file_path);
    let canon_sig = canonical_slot_signature(slot, fence);
    let mut parts = Vec::new();
    if !one_hop_context.trim().is_empty() {
        parts.push(format!("1-Hop Dependencies:\n{}", one_hop_context.trim()));
    }
    if cfg.include_file_header && !skeleton.header_imports.trim().is_empty() {
        parts.push(format!("File Header & Imports:\n{}", skeleton.header_imports.trim()));
    }
    let module_decls = extract_module_declarations(skeleton, 600);
    if !module_decls.is_empty() {
        parts.push(format!("Module Constants & Types:\n{module_decls}"));
    }
    let sibling_sigs = extract_sibling_signatures(skeleton, slot, 600);
    if !sibling_sigs.is_empty() {
        parts.push(format!(
            "Available Sibling Functions in this Module (call directly instead of duplicating logic):\n{sibling_sigs}"
        ));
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
    let rules = skeleton.rules.trim();
    if !rules.is_empty() {
        let clipped: String = rules.chars().take(RULES_CHARS).collect();
        parts.push(format!("Task Rules for this module (the body must follow every one that applies):\n{clipped}"));
    }
    let scope = match &slot.class_name {
        Some(cls) if !cls.trim().is_empty() => format!("class {cls} in {}", slot.file_path),
        _ => slot.file_path.clone(),
    };
    parts.push(format!(
        "Language: {fence}\nTarget: {scope}\nSlot: {}\nSpec: {}\nRules: Write idiomatic {fence} production code only. No docstrings or prose. Complete ONLY the body of `{}`.",
        slot.slot_id,
        if slot.description.trim().is_empty() {
            canon_sig.as_str()
        } else {
            slot.description.as_str()
        },
        canon_sig.as_str()
    ));
    let ext_contract = slot.external_test_context.trim();
    let unit_contract = slot.unit_test_code.trim();
    if !ext_contract.is_empty() {
        let clipped_ext: String = ext_contract.chars().take(1200).collect();
        if !unit_contract.is_empty() && !clipped_ext.contains(unit_contract) {
            let clipped_unit: String = unit_contract.chars().take(400).collect();
            parts.push(format!(
                "Verification Contract (exact assertions that must pass):\n{clipped_ext}\n{clipped_unit}"
            ));
        } else {
            parts.push(format!(
                "Verification Contract (exact assertions that must pass):\n{clipped_ext}"
            ));
        }
    } else if !unit_contract.is_empty() {
        let clipped_test: String = unit_contract.chars().take(600).collect();
        parts.push(format!("Verification Contract (must pass):\n{clipped_test}"));
    }
    if let Some(err) = repair_error.filter(|e| !e.trim().is_empty()) {
        if let Some(diag) = extract_assertion_diagnosis(err) {
            parts.push(format!("Exact Failing Assertion:\n{diag}"));
        }
        if let Some(prev) = previous_code.filter(|p| !p.trim().is_empty()) {
            let clipped_prev: String = prev.trim_end().chars().take(900).collect();
            parts.push(format!(
                "Your Previous Attempt (FAILED — fix ONLY the bug causing the failure, do NOT repeat unchanged):\n{clipped_prev}"
            ));
        }
        let clipped = compact_traceback(err, 900);
        parts.push(format!("Previous Failure / Traceback:\n{clipped}"));
    }
    parts.join("\n\n")
}

/// Strips closing fences, surrounding prose, and duplicate signatures while normalizing
/// indentation cleanly inside `slot`.
pub fn normalize_slot_code(slot: &SlotSpec, raw_body: &str) -> String {
    let fence = language_fence(&slot.file_path);
    let de_thought = strip_think_blocks(raw_body);
    let mut s = de_thought.trim_end();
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

    if is_brace_lang(fence) {
        return normalize_brace_slot_code(slot, s);
    }

    let mut cleaned = s.trim_start_matches('\n').to_string();

    // Strip any echoed `def <func_name>(...) -> ...:` header line (even if return type spacing varies)
    let sig_trimmed_owned = canonical_slot_signature(slot, fence);
    let sig_trimmed = sig_trimmed_owned.as_str();
    if let Some(rest) = cleaned.trim_start().strip_prefix(sig_trimmed) {
        cleaned = rest.trim_start_matches('\n').to_string();
    } else if let Some(rest) = cleaned.trim_start().strip_prefix(slot.signature.trim()) {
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
            let mut header_end = pos;
            let mut p_depth: i32 = 0;
            for (rel_i, l) in raw_lines[pos..].iter().enumerate() {
                for ch in l.chars() {
                    match ch {
                        '(' | '[' => p_depth += 1,
                        ')' | ']' => p_depth -= 1,
                        _ => {}
                    }
                }
                header_end = pos + rel_i;
                if p_depth <= 0 && l.trim_end().ends_with(':') {
                    break;
                }
            }
            let mut body_lines = Vec::new();
            for line in &raw_lines[header_end + 1..] {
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
    let sig_line = sig_trimmed
        .lines()
        .enumerate()
        .map(|(i, l)| if i == 0 || slot.indent.is_empty() || l.starts_with(&slot.indent) {
            format!("{}{}", if i == 0 { slot.indent.as_str() } else { "" }, l)
        } else {
            format!("{}{}", slot.indent, l)
        })
        .collect::<Vec<_>>()
        .join("\n");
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

fn has_word_boundary_before(line: &str, needle: &str) -> bool {
    let mut from = 0usize;
    while let Some(rel) = line[from..].find(needle) {
        let idx = from + rel;
        let ok_before = idx == 0
            || line[..idx]
                .chars()
                .next_back()
                .map(|c| !c.is_alphanumeric() && c != '_')
                .unwrap_or(true);
        if ok_before {
            return true;
        }
        from = idx + needle.len();
    }
    false
}

fn is_braced_sig_header(trimmed: &str, func_name: &str) -> bool {
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with("if ")
        || trimmed.starts_with("if(")
        || trimmed.starts_with("for ")
        || trimmed.starts_with("for(")
        || trimmed.starts_with("while ")
        || trimmed.starts_with("while(")
        || trimmed.starts_with("return ")
        || trimmed.starts_with("await ")
    {
        return false;
    }
    let call_paren = format!("{func_name}(");
    let call_gen = format!("{func_name}<");
    let arrow_const = format!("const {func_name} ");
    let arrow_eq = format!("const {func_name}=");
    let export_arrow = format!("export const {func_name} ");
    if has_word_boundary_before(trimmed, &call_paren) || has_word_boundary_before(trimmed, &call_gen) {
        let decl_head = trimmed.starts_with(func_name)
            || trimmed.starts_with("pub")
            || trimmed.starts_with("fn ")
            || trimmed.starts_with("async ")
            || trimmed.starts_with("unsafe ")
            || trimmed.starts_with("extern ")
            || trimmed.starts_with("export ")
            || trimmed.starts_with("function ")
            || trimmed.starts_with("func ")
            || trimmed.starts_with("fun ")
            || trimmed.starts_with("suspend ")
            || trimmed.starts_with("public ")
            || trimmed.starts_with("private ")
            || trimmed.starts_with("protected ")
            || trimmed.starts_with("static ")
            || trimmed.starts_with("final ")
            || trimmed.starts_with("abstract ")
            || trimmed.starts_with("override ")
            || trimmed.starts_with("default ")
            || trimmed.ends_with('{')
            || trimmed.ends_with(')');
        return decl_head;
    }
    trimmed.starts_with(&arrow_const) || trimmed.starts_with(&arrow_eq) || trimmed.starts_with(&export_arrow)
}

fn is_python_stub_only(code: &str) -> bool {
    let body_lines: Vec<&str> = code
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("def ") && !l.starts_with("async def "))
        .collect();
    !body_lines.is_empty() && body_lines.iter().all(|l| *l == "pass" || *l == "...")
}

fn brace_depth_ignoring_literals(lines: &[&str], fence: &str) -> i32 {
    let src = lines.join("\n");
    let b = src.as_bytes();
    let len = b.len();
    let mut i = 0usize;
    let mut depth = 1i32;
    let is_rust = fence == "rust";
    let supports_backtick = matches!(fence, "typescript" | "javascript" | "go");
    while i < len {
        if i + 1 < len && b[i] == b'/' && b[i + 1] == b'/' {
            i += 2;
            while i < len && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            let mut cdepth = 1usize;
            while i < len && cdepth > 0 {
                if i + 1 < len && b[i] == b'/' && b[i + 1] == b'*' {
                    cdepth += 1;
                    i += 2;
                } else if i + 1 < len && b[i] == b'*' && b[i + 1] == b'/' {
                    cdepth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if is_rust && b[i] == b'r' {
            let mut j = i + 1;
            let mut hashes = 0usize;
            while j < len && b[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && b[j] == b'"' && (i == 0 || !b[i - 1].is_ascii_alphanumeric()) {
                i = j + 1;
                while i < len {
                    if b[i] == b'"' {
                        let mut k = i + 1;
                        let mut matched = 0usize;
                        while matched < hashes && k < len && b[k] == b'#' {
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
        if supports_backtick && b[i] == b'`' {
            i += 1;
            while i < len {
                if b[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if i + 1 < len && b[i] == b'$' && b[i + 1] == b'{' {
                    i += 2;
                    let mut expr_depth = 1i32;
                    while i < len && expr_depth > 0 {
                        if b[i] == b'{' {
                            expr_depth += 1;
                        } else if b[i] == b'}' {
                            expr_depth -= 1;
                        } else if b[i] == b'"' || b[i] == b'\'' {
                            let q = b[i];
                            i += 1;
                            while i < len {
                                if b[i] == b'\\' { i = (i + 2).min(len); }
                                else if b[i] == q { break; }
                                else { i += 1; }
                            }
                        }
                        i += 1;
                    }
                } else if b[i] == b'`' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if b[i] == b'\'' {
            if !is_rust {
                i += 1;
                while i < len {
                    if b[i] == b'\\' {
                        i = (i + 2).min(len);
                    } else if b[i] == b'\'' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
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
            depth += 1;
        } else if b[i] == b'}' {
            depth -= 1;
        }
        i += 1;
    }
    depth
}

fn normalize_brace_slot_code(slot: &SlotSpec, raw_cleaned: &str) -> String {
    let fence = language_fence(&slot.file_path);
    let mut sig_trimmed = slot.signature.trim().to_string();
    if !sig_trimmed.ends_with('{') {
        sig_trimmed.push_str(" {");
    }
    let sig_line = format!("{}{sig_trimmed}", slot.indent);
    let body_indent = format!("{}    ", slot.indent);

    let mut work = raw_cleaned.trim_start_matches('\n').to_string();
    let raw_sig_no_brace = slot.signature.trim();
    if let Some(rest) = work.trim_start().strip_prefix(&sig_trimmed) {
        work = rest.trim_start_matches('\n').to_string();
    } else if let Some(rest) = work.trim_start().strip_prefix(raw_sig_no_brace) {
        work = rest.trim_start_matches(|c: char| c == ' ' || c == '\t' || c == '{' || c == '\n').to_string();
    } else {
        let raw_lines: Vec<&str> = work.lines().collect();
        if let Some(pos) = raw_lines.iter().position(|l| is_braced_sig_header(l.trim_start(), &slot.func_name)) {
            let mut start_after = pos + 1;
            if !raw_lines[pos].contains('{') {
                while start_after < raw_lines.len() && !raw_lines[start_after].contains('{') {
                    start_after += 1;
                }
                if start_after < raw_lines.len() {
                    start_after += 1;
                }
            }
            if start_after <= raw_lines.len() {
                work = raw_lines[start_after..].join("\n");
            }
        }
    }

    let mut lines: Vec<&str> = work.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.first().is_some_and(|l| l.trim() == "{") {
        lines.remove(0);
    }

    // Drop trailing standalone closing brace of the function itself; re-emit aligned at slot.indent below.
    while lines.last().is_some_and(|l| l.trim() == "}") {
        // Check depth of lines[..len-1] starting from function's opening `{` (depth = 1).
        let depth = brace_depth_ignoring_literals(&lines[..lines.len() - 1], fence);
        if depth <= 1 {
            lines.pop();
        } else {
            break;
        }
    }

    if lines.is_empty() {
        return String::new();
    }

    let mut indents: Vec<usize> = lines
        .iter()
        .map(|l| l.len().saturating_sub(l.trim_start().len()))
        .collect();
    if lines.len() >= 2 && indents[0] == 0 {
        if let Some(&min_rest) = indents[1..].iter().min() {
            if min_rest > 0 {
                let first_opens = lines[0].trim_end().ends_with('{');
                indents[0] = if first_opens && indents[1] == min_rest {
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
    out.push_str(&slot.indent);
    out.push_str("}\n");
    out
}

/// Executes single-function slot filling with header injection, assistant code-prefill,
/// and `finish_reason == "length"` auto-continuation (plus 1 non-prefill fallback retry on empty output).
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
    fill_slot_with_attempt(
        backend,
        role,
        system,
        skeleton,
        slot,
        one_hop_context,
        repair_error,
        None,
        cfg,
    )
}

/// Executes single-function slot filling while optionally showing `previous_code` for reflection.
#[allow(clippy::too_many_arguments)]
pub fn fill_slot_with_attempt(
    backend: &dyn LtpInferenceBackend,
    role: TriangleRole,
    system: &str,
    skeleton: &ModuleSkeleton,
    slot: &SlotSpec,
    one_hop_context: &str,
    repair_error: Option<&str>,
    previous_code: Option<&str>,
    cfg: &SlotFillConfig,
) -> Result<SlotFillResult, String> {
    let fence = language_fence(&slot.file_path);
    let prefill = build_slot_prefill(slot, fence);
    let prompt = build_slot_prompt_with_attempt(
        skeleton,
        slot,
        one_hop_context,
        repair_error,
        previous_code,
        cfg,
    );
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
        latent_plug_id: cfg.latent_plug_id.clone(),
    })?;
    in_tok_sum += resp.in_tokens;
    out_tok_sum += resp.out_tokens;
    lat_sum += resp.latency_ms;
    raw_acc.push_str(&resp.text);
    let mut is_local = resp.is_local;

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
            latent_plug_id: cfg.latent_plug_id.clone(),
        })?;
        in_tok_sum += resp.in_tokens;
        out_tok_sum += resp.out_tokens;
        lat_sum += resp.latency_ms;
        raw_acc.push_str(trim_continuation_overlap(&raw_acc, &resp.text));
    }

    let mut code = normalize_slot_code(slot, &raw_acc);
    let empty_or_stub = raw_acc.trim().is_empty()
        || code.trim().is_empty()
        || (!is_brace_lang(fence) && is_python_stub_only(&code));
    if empty_or_stub {
        let retry_prompt = format!(
            "{prompt}\n\nIMPORTANT: Output ONLY a single ```{fence} code block containing the complete implementation of `{}` (signature + non-empty body).",
            canonical_slot_signature(slot, fence)
        );
        let retry_budget = if backend.role_is_local(role) {
            cfg.slot_budget_tokens.max(512)
        } else {
            cfg.slot_budget_tokens.max(1024)
        };
        let retry_resp = backend.complete(&CompletionRequest {
            role,
            system: system.to_string(),
            messages: vec![ChatMessage::user(retry_prompt)],
            assistant_prefill: None,
            stop: Vec::new(),
            max_tokens: retry_budget,
            temperature: cfg.temperature.max(0.25),
            latent_plug_id: cfg.latent_plug_id.clone(),
        })?;
        in_tok_sum += retry_resp.in_tokens;
        out_tok_sum += retry_resp.out_tokens;
        lat_sum += retry_resp.latency_ms;
        is_local = retry_resp.is_local;
        let retry_code = normalize_slot_code(slot, &retry_resp.text);
        if retry_resp.text.trim().is_empty()
            || retry_code.trim().is_empty()
            || (!is_brace_lang(fence) && is_python_stub_only(&retry_code))
        {
            return Err("inference backend returned empty slot completion".into());
        }
        raw_acc = retry_resp.text.clone();
        resp = retry_resp;
        code = retry_code;
    }

    let truncated = resp.finish_reason == "length";

    Ok(SlotFillResult {
        code,
        raw_completion: raw_acc,
        continuations_used,
        truncated,
        total_in_tokens: in_tok_sum,
        total_out_tokens: out_tok_sum,
        total_latency_ms: lat_sum,
        is_local,
        prompt,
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
                ..Default::default()
            }],
            rules: String::new(),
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
            ..Default::default()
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

    #[test]
    fn rust_slot_normalization_aligns_closing_brace_without_python_pass() {
        let slot = SlotSpec {
            slot_id: "demo.rs::add".into(),
            file_path: "demo.rs".into(),
            class_name: None,
            func_name: "add".into(),
            signature: "pub fn add(a: i32, b: i32) -> i32".into(),
            indent: "".into(),
            description: "sum two ints".into(),
            unit_test_code: "".into(),
            ..Default::default()
        };
        let prefill = build_slot_prefill(&slot, "rust");
        assert_eq!(prefill, "```rust\npub fn add(a: i32, b: i32) -> i32 {\n");

        let normalized = normalize_slot_code(&slot, "    a + b\n}");
        assert_eq!(
            normalized,
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n"
        );
        assert!(!normalized.contains("pass"));
    }

    struct EmptyPrefillThenOkBackend {
        calls: Mutex<Vec<CompletionRequest>>,
    }

    impl LtpInferenceBackend for EmptyPrefillThenOkBackend {
        fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
            let mut g = self.calls.lock().unwrap();
            g.push(req.clone());
            if req.assistant_prefill.is_some() {
                Ok(CompletionResponse {
                    text: "".into(),
                    finish_reason: "stop".into(),
                    in_tokens: 40,
                    out_tokens: 0,
                    latency_ms: 5,
                    is_local: true,
                })
            } else {
                Ok(CompletionResponse {
                    text: "```rust\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n```".into(),
                    finish_reason: "stop".into(),
                    in_tokens: 55,
                    out_tokens: 14,
                    latency_ms: 12,
                    is_local: true,
                })
            }
        }
    }

    #[test]
    fn empty_prefill_triggers_non_prefill_retry_and_succeeds() {
        let slot = SlotSpec {
            slot_id: "demo.rs::add".into(),
            file_path: "demo.rs".into(),
            class_name: None,
            func_name: "add".into(),
            signature: "pub fn add(a: i32, b: i32) -> i32 {".into(),
            indent: "".into(),
            description: "return a + b".into(),
            unit_test_code: "".into(),
            ..Default::default()
        };
        let skel = ModuleSkeleton {
            file_path: "demo.rs".into(),
            header_imports: String::new(),
            skeleton_code: "pub fn add(a: i32, b: i32) -> i32 {\n    todo!()\n}\n".into(),
            slots: vec![slot.clone()],
            rules: String::new(),
            module_integration_test: String::new(),
        };
        let backend = EmptyPrefillThenOkBackend {
            calls: Mutex::new(Vec::new()),
        };
        let res = fill_slot(
            &backend,
            TriangleRole::Telemach,
            SYSTEM_SLOT_SURGEON,
            &skel,
            &slot,
            "",
            None,
            &SlotFillConfig::default(),
        )
        .unwrap();
        assert_eq!(backend.calls.lock().unwrap().len(), 2);
        assert!(res.code.contains("a + b"));
        assert!(!res.code.contains("pass"));
    }

    #[test]
    fn slot_prompt_includes_module_constants_contract_and_trims_overlap() {
        let slot = SlotSpec {
            slot_id: "m.py::calc".into(),
            file_path: "m.py".into(),
            class_name: None,
            func_name: "calc".into(),
            signature: "def calc(x):".into(),
            indent: "".into(),
            description: "compute using FACTOR".into(),
            unit_test_code: "assert calc(2) == 20".into(),
            ..Default::default()
        };
        let skel = ModuleSkeleton {
            file_path: "m.py".into(),
            header_imports: "import math".into(),
            skeleton_code: "import math\n\nFACTOR = 10\n\ndef calc(x):\n    pass\n".into(),
            slots: vec![slot.clone()],
            rules: String::new(),
            module_integration_test: String::new(),
        };
        let prompt = build_slot_prompt(&skel, &slot, "", None, &SlotFillConfig::default());
        assert!(prompt.contains("FACTOR = 10"), "{prompt}");
        assert!(prompt.contains("assert calc(2) == 20"), "{prompt}");
        assert_eq!(
            trim_continuation_overlap("    savings_cents =", "savings_cents = 10"),
            " 10"
        );

        let helper = SlotSpec {
            slot_id: "m.py::helper".into(),
            file_path: "m.py".into(),
            class_name: None,
            func_name: "helper".into(),
            signature: "def helper(v: int) -> int:".into(),
            indent: "".into(),
            description: "double v".into(),
            unit_test_code: String::new(),
            ..Default::default()
        };
        let mut skel2 = skel.clone();
        skel2.slots.push(helper);
        let p2 = build_slot_prompt(&skel2, &slot, "", None, &SlotFillConfig::default());
        assert!(p2.contains("Available Sibling Functions"), "{p2}");
        assert!(p2.contains("def helper(v: int) -> int:"), "{p2}");
        assert!(!p2.contains("Available Sibling Functions in this Module (call directly instead of duplicating logic):\ndef calc"), "{p2}");
    }

    #[test]
    fn canonical_signature_and_compact_traceback_prevent_def_loss_and_keep_error_tail() {
        let mut slot = SlotSpec {
            slot_id: "billing.py::is_local_event".into(),
            file_path: "billing.py".into(),
            class_name: None,
            func_name: "is_local_event".into(),
            signature: "is_local_event(provider, model, role):".into(),
            indent: "".into(),
            description: "check local".into(),
            unit_test_code: "".into(),
            ..Default::default()
        };
        assert_eq!(
            canonical_slot_signature(&slot, "python"),
            "def is_local_event(provider, model, role):"
        );
        assert_eq!(
            build_slot_prefill(&slot, "python"),
            "```python\ndef is_local_event(provider, model, role):\n"
        );
        let normalized = normalize_slot_code(&slot, "    return True\n```");
        assert!(
            normalized.starts_with("def is_local_event(provider, model, role):"),
            "normalized must include `def `: {normalized}"
        );

        slot.signature = "async def fetch(url: str) -> str".into();
        assert_eq!(
            canonical_slot_signature(&slot, "python"),
            "async def fetch(url: str) -> str:"
        );

        let verbose = format!(
            "=== test session starts ===\nplatform linux\nrootdir: /tmp/app\n{}\nAssertionError: expected 42 got 0",
            "frame line with stack noise\n".repeat(60)
        );
        let compact = compact_traceback(&verbose, 160);
        assert!(compact.contains("AssertionError: expected 42 got 0"), "{compact}");
        assert!(!compact.contains("platform linux"), "{compact}");
        assert!(compact.chars().count() <= 170, "len={}", compact.chars().count());
    }

    #[test]
    fn assertion_diagnosis_and_previous_attempt_reflection_prompt() {
        let slot = SlotSpec {
            slot_id: "m.py::grade".into(),
            file_path: "m.py".into(),
            class_name: None,
            func_name: "grade".into(),
            signature: "def grade(x: int) -> str:".into(),
            indent: "".into(),
            description: "grade score".into(),
            unit_test_code: "assert grade(65) == 'B'".into(),
            external_test_context: "def test_grade():\n    assert grade(65) == 'B'\n    assert grade(0) == 'idle'".into(),
        };
        let skel = ModuleSkeleton {
            file_path: "m.py".into(),
            header_imports: String::new(),
            skeleton_code: "def grade(x: int) -> str:\n    pass\n".into(),
            slots: vec![slot.clone()],
            rules: String::new(),
            module_integration_test: String::new(),
        };
        let tb = "tests/test_m.py:12:\n>       assert grade(65) == 'B'\nE       AssertionError: assert 'C' == 'B'\n";
        let diag = extract_assertion_diagnosis(tb).unwrap();
        assert!(diag.contains("assert grade(65) == 'B'"), "{diag}");
        assert!(diag.contains("AssertionError"), "{diag}");

        let prompt = build_slot_prompt_with_attempt(
            &skel,
            &slot,
            "",
            Some(tb),
            Some("def grade(x: int) -> str:\n    return 'C'"),
            &SlotFillConfig::default(),
        );
        assert!(prompt.contains("exact assertions that must pass"), "{prompt}");
        assert!(prompt.contains("assert grade(0) == 'idle'"), "{prompt}");
        assert!(prompt.contains("Exact Failing Assertion:"), "{prompt}");
        assert!(prompt.contains("Your Previous Attempt (FAILED"), "{prompt}");
        assert!(prompt.contains("return 'C'"), "{prompt}");
    }
}
