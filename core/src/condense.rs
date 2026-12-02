//! Rules that shorten the output of build and test commands without a model.
//!
//! The model that reads the shortened text never counts: the counts come from here, one number for errors, one for
//! warnings, one for failed tests, one for passed tests, and are written as "counted by Penelope". A format that no
//! rule knows (a JSON list, a grep result, a log of another tool) returns `None`, and `run` hands it to the weaker
//! model as before. Formats: cargo and rustc, pytest, jest and npm, tsc, go.
//!
//! Paper 101 measured the model as a condenser: it found every error line and every failed test and failed at
//! counting (3 of 25 answers right). The rules find the same lines and count by code.

use regex::Regex;
use std::sync::OnceLock;

/// Whether the rules run before the weaker model. Config `condense`: `rules` or `model`. Decided by Paper 110.
pub const DEFAULT_RULES: bool = true;

pub fn enabled(ctx: &crate::config::Ctx) -> bool {
    match ctx.cfg["condense"].as_str().map(|s| s.trim().to_lowercase()) {
        Some(m) if m == "rules" => true,
        Some(m) if m == "model" => false,
        _ => DEFAULT_RULES,
    }
}

/// Error blocks shown at most, failed test names shown at most. The rest is counted and left in the raw file.
const MAX_BLOCKS: usize = 12;
const MAX_NAMES: usize = 40;
const MAX_LINE: usize = 220;

pub struct Condensed {
    pub kind: &'static str,
    pub text: String,
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("condense pattern"))
}

fn clip(line: &str) -> String {
    let t = line.trim_end();
    if t.chars().count() <= MAX_LINE { t.to_string() } else { format!("{}...", t.chars().take(MAX_LINE).collect::<String>()) }
}

#[derive(Default)]
struct Found {
    kind: &'static str,
    /// Error blocks: the first line and the lines that belong to it.
    blocks: Vec<Vec<String>>,
    warnings: usize,
    failed: Vec<String>,
    /// Detail lines per failed test (panic message, assertion), in the order of `failed`.
    detail: Vec<(String, Vec<String>)>,
    passed: usize,
    summary: Vec<String>,
}

fn push_unique(v: &mut Vec<String>, s: String) {
    if !v.contains(&s) {
        v.push(s);
    }
}

// ---- cargo and rustc ----

fn rust(text: &str) -> Option<Found> {
    static DIAG: OnceLock<Regex> = OnceLock::new();
    static TEST: OnceLock<Regex> = OnceLock::new();
    static HEAD: OnceLock<Regex> = OnceLock::new();
    static PANIC: OnceLock<Regex> = OnceLock::new();
    let diag = re(&DIAG, r"^(error|warning)(\[E[0-9]+\])?: ");
    let test = re(&TEST, r"^test (\S+) \.\.\. (ok|FAILED|ignored)\b");
    let head = re(&HEAD, r"^---- (\S+) stdout ----$");
    let panic = re(&PANIC, r"panicked at ");
    let lines: Vec<&str> = text.lines().collect();
    let known = lines.iter().any(|l| test.is_match(l) || l.starts_with("running ") && l.contains(" test"))
        || (lines.iter().any(|l| diag.is_match(l)) && lines.iter().any(|l| l.trim_start().starts_with("--> ") || l.contains("Compiling ") || l.contains("could not compile") || l.starts_with("error: aborting")));
    if !known {
        return None;
    }
    let mut f = Found { kind: "cargo", ..Default::default() };
    let mut i = 0;
    let mut current: Option<String> = None;
    while i < lines.len() {
        let l = lines[i];
        if let Some(c) = test.captures(l) {
            match &c[2] {
                "FAILED" => push_unique(&mut f.failed, c[1].to_string()),
                "ok" => f.passed += 1,
                _ => {}
            }
        } else if let Some(c) = head.captures(l) {
            current = Some(c[1].to_string());
            f.detail.push((c[1].to_string(), Vec::new()));
        } else if l.starts_with("failures:") || l.starts_with("test result:") {
            current = None;
            if l.starts_with("test result:") {
                f.summary.push(l.trim().to_string());
            }
        } else if let (Some(name), true) = (&current, !l.trim().is_empty()) {
            if let Some((_, d)) = f.detail.iter_mut().rev().find(|(n, _)| n == name) {
                if d.len() < 5 && (panic.is_match(l) || !d.is_empty() || !l.starts_with("note:")) {
                    d.push(clip(l));
                }
            }
        } else if let Some(c) = diag.captures(l) {
            let is_error = &c[1] == "error";
            let msg = &l[c[0].len()..];
            let trailer = msg.contains("warning") && msg.contains("emitted") || msg.starts_with("could not compile") || msg.starts_with("aborting due to");
            if trailer {
                if is_error && msg.starts_with("could not compile") { f.summary.push(l.trim().to_string()); }
                else if !is_error { f.summary.push(l.trim().to_string()); }
            } else if is_error {
                let mut block = vec![clip(l)];
                let mut j = i + 1;
                while j < lines.len() && !lines[j].trim().is_empty() && block.len() < 12 && !diag.is_match(lines[j]) {
                    block.push(clip(lines[j]));
                    j += 1;
                }
                if !f.blocks.contains(&block) { f.blocks.push(block); }
                i = j;
                continue;
            } else {
                f.warnings += 1;
            }
        }
        i += 1;
    }
    for l in lines.iter().rev().take(40) {
        if l.contains("Finished ") || l.contains("Running ") && l.contains("target/") { push_unique(&mut f.summary, l.trim().to_string()); break; }
    }
    Some(f)
}

// ---- pytest ----

fn pytest(text: &str) -> Option<Found> {
    static FAIL: OnceLock<Regex> = OnceLock::new();
    static SUM: OnceLock<Regex> = OnceLock::new();
    static SECT: OnceLock<Regex> = OnceLock::new();
    static PASSLINE: OnceLock<Regex> = OnceLock::new();
    let fail = re(&FAIL, r"^(FAILED|ERROR) (\S+\.py(::\S+)*)");
    let sum = re(&SUM, r"^=+ .*\b(passed|failed|error|errors|no tests ran)\b.* in [0-9.]+s.*=+$");
    let sect = re(&SECT, r"^_{3,} (.+?) _{3,}$");
    let passline = re(&PASSLINE, r"^\S+\.py::\S+ PASSED");
    let lines: Vec<&str> = text.lines().collect();
    let known = lines.iter().any(|l| l.starts_with("=") && l.contains("test session starts") || l.contains("short test summary info") || fail.is_match(l) || sum.is_match(l));
    if !known {
        return None;
    }
    let mut f = Found { kind: "pytest", ..Default::default() };
    let mut section: Option<usize> = None;
    for l in &lines {
        if let Some(c) = fail.captures(l) {
            push_unique(&mut f.failed, format!("{}{}", &c[1].replace("FAILED", "").replace("ERROR", "ERROR "), &c[2]));
            // The short summary carries the message after " - ".
            if let Some((_, msg)) = l.split_once(" - ") {
                let name = c[2].to_string();
                if !f.detail.iter().any(|(n, _)| n.ends_with(&name) || name.ends_with(n.as_str())) {
                    f.detail.push((name, vec![clip(msg)]));
                }
            }
        } else if sum.is_match(l) {
            f.summary.push(l.trim_matches('=').trim().to_string());
        } else if let Some(c) = sect.captures(l) {
            f.detail.push((c[1].to_string(), Vec::new()));
            section = Some(f.detail.len() - 1);
        } else if l.starts_with("=") {
            section = None;
        } else if let Some(s) = section {
            let d = &mut f.detail[s].1;
            let trimmed = l.trim_start();
            if (l.starts_with("E ") || l.starts_with("E\t")) && d.len() < 6 {
                d.push(clip(l));
            } else if d.len() < 8 && !trimmed.is_empty() && l.contains(".py:") && l.trim_end().ends_with(|c: char| c.is_alphanumeric()) && l.split(':').count() >= 3 && !l.starts_with(' ') {
                d.push(clip(l));
            }
        } else if passline.is_match(l) {
            f.passed += 1;
        }
    }
    Some(f)
}

// ---- jest, npm, tsc ----

fn node(text: &str) -> Option<Found> {
    static FAIL: OnceLock<Regex> = OnceLock::new();
    static TSC: OnceLock<Regex> = OnceLock::new();
    static NPM: OnceLock<Regex> = OnceLock::new();
    let fail = re(&FAIL, r"^\s*(FAIL) (\S+)");
    let tsc = re(&TSC, r"^(\S+)(\(\d+,\d+\)|:\d+:\d+)(:| -) error TS\d+");
    let npm = re(&NPM, r"^npm (ERR!|error)");
    let lines: Vec<&str> = text.lines().collect();
    let known = lines.iter().any(|l| fail.is_match(l) || tsc.is_match(l) || npm.is_match(l) || l.starts_with("Tests:") && l.contains("total") || l.starts_with("Test Suites:"));
    if !known {
        return None;
    }
    let mut f = Found { kind: "node", ..Default::default() };
    for (i, l) in lines.iter().enumerate() {
        if let Some(c) = fail.captures(l) {
            push_unique(&mut f.failed, c[2].to_string());
        } else if l.trim_start().starts_with("● ") && !l.contains("Console") {
            let name = l.trim_start().trim_start_matches("● ").to_string();
            let mut d = Vec::new();
            for m in lines.iter().skip(i + 1).take(14) {
                if m.trim().is_empty() { if !d.is_empty() { break; } else { continue; } }
                if d.len() < 4 { d.push(clip(m)); }
            }
            if !f.detail.iter().any(|(n, _)| *n == name) { f.detail.push((name.clone(), d)); }
            push_unique(&mut f.failed, name);
        } else if tsc.is_match(l) {
            let block = vec![clip(l)];
            if !f.blocks.contains(&block) { f.blocks.push(block); }
        } else if l.starts_with("Tests:") || l.starts_with("Test Suites:") {
            f.summary.push(l.trim().to_string());
        } else if npm.is_match(l) && f.blocks.len() < 8 && !l.contains("A complete log") {
            let block = vec![clip(l)];
            if !f.blocks.contains(&block) { f.blocks.push(block); }
        } else if l.trim_start().starts_with("✓ ") || l.trim_start().starts_with("√ ") {
            f.passed += 1;
        }
    }
    // The `FAIL file` lines name suites; the `●` lines name tests. Both count as failed entries only once each.
    Some(f)
}

// ---- go ----

fn go(text: &str) -> Option<Found> {
    static FAIL: OnceLock<Regex> = OnceLock::new();
    static PKG: OnceLock<Regex> = OnceLock::new();
    static ERR: OnceLock<Regex> = OnceLock::new();
    let fail = re(&FAIL, r"^\s*--- (FAIL|PASS): (\S+)");
    let pkg = re(&PKG, r"^(ok|FAIL)\s+(\S+)\s+([0-9.]+s|\(cached\)|\[)");
    let err = re(&ERR, r"^(\S+\.go):(\d+)(:\d+)?: .+");
    let lines: Vec<&str> = text.lines().collect();
    let known = lines.iter().any(|l| fail.is_match(l) || pkg.is_match(l) || l.starts_with("# ") && lines.iter().any(|m| err.is_match(m)) || l.starts_with("panic: ") && lines.iter().any(|m| m.contains(".go:")));
    if !known {
        return None;
    }
    let mut f = Found { kind: "go", ..Default::default() };
    for (i, l) in lines.iter().enumerate() {
        if let Some(c) = fail.captures(l) {
            if &c[1] == "FAIL" { push_unique(&mut f.failed, c[2].to_string()); } else { f.passed += 1; }
        } else if let Some(c) = pkg.captures(l) {
            if &c[1] == "FAIL" { f.summary.push(l.trim().to_string()); }
        } else if err.is_match(l) && !l.starts_with("    ") {
            let block = vec![clip(l)];
            if !f.blocks.contains(&block) { f.blocks.push(block); }
        } else if l.starts_with("panic: ") {
            let mut block = vec![clip(l)];
            for m in lines.iter().skip(i + 1).take(8) {
                if m.contains(".go:") { block.push(clip(m)); if block.len() >= 3 { break; } }
            }
            if !f.blocks.contains(&block) { f.blocks.push(block); }
        }
        // Lines under a failed test (`    file_test.go:12: message`) belong to it.
        if l.starts_with("    ") && err.is_match(l.trim_start()) {
            if let Some(last) = f.failed.last().cloned() {
                if let Some((_, d)) = f.detail.iter_mut().find(|(n, _)| *n == last) { if d.len() < 4 { d.push(clip(l)); } }
                else { f.detail.push((last, vec![clip(l)])); }
            }
        }
    }
    Some(f)
}

/// Shortens the output of a build or test command by rules. `None` when no rule knows the format.
pub fn extract(text: &str) -> Option<Condensed> {
    let found = rust(text).or_else(|| pytest(text)).or_else(|| node(text)).or_else(|| go(text))?;
    Some(Condensed { kind: found.kind, text: render(&found, text) })
}

fn render(f: &Found, text: &str) -> String {
    let mut out = String::new();
    let errors = f.blocks.len();
    out.push_str(&format!("Counted by Penelope, not by a model: {} error block{}, {} warning{}, {} failed test{}, {} passed test{} listed in the output.\n",
        errors, if errors == 1 { "" } else { "s" }, f.warnings, if f.warnings == 1 { "" } else { "s" },
        f.failed.len(), if f.failed.len() == 1 { "" } else { "s" }, f.passed, if f.passed == 1 { "" } else { "s" }));
    if !f.blocks.is_empty() {
        out.push_str("Errors:\n");
        for b in f.blocks.iter().take(MAX_BLOCKS) {
            for l in b { out.push_str(l); out.push('\n'); }
        }
        if f.blocks.len() > MAX_BLOCKS {
            out.push_str(&format!("... {} more error blocks are in the raw output.\n", f.blocks.len() - MAX_BLOCKS));
        }
    }
    if !f.failed.is_empty() {
        out.push_str(&format!("Failed tests ({}):\n", f.failed.len()));
        for name in f.failed.iter().take(MAX_NAMES) {
            out.push_str(&format!("  {}\n", name));
            if let Some((_, d)) = f.detail.iter().find(|(n, _)| n == name || n.ends_with(name.as_str()) || name.ends_with(n.as_str())) {
                for l in d { out.push_str(&format!("    {}\n", l.trim_start())); }
            }
        }
        if f.failed.len() > MAX_NAMES {
            out.push_str(&format!("  ... {} more failed tests are in the raw output.\n", f.failed.len() - MAX_NAMES));
        }
    }
    if !f.summary.is_empty() {
        out.push_str("Summary lines:\n");
        for l in f.summary.iter().take(6) { out.push_str(&format!("{}\n", clip(l))); }
    }
    if errors == 0 && f.failed.is_empty() {
        out.push_str("No error and no failed test found. Last 6 lines:\n");
        let tail: Vec<&str> = text.trim_end().lines().rev().take(6).collect();
        for l in tail.into_iter().rev() { out.push_str(&format!("{}\n", clip(l))); }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD: &str = "   Compiling a v0.1.0 (12 ms)\n   Compiling b v0.1.1 (13 ms)\nerror[E0308]: mismatched types\n  --> src/io/lib.rs:42:9\n   |\n42 |     let x: u32 = \"a\";\n   |            ---   ^^^ expected `u32`, found `&str`\n   |            |\n   |            expected due to this\n\nwarning: unused variable: `y`\n --> src/a.rs:3:9\n\nwarning: 2 warnings emitted\nerror: could not compile `app` due to previous error\n";

    #[test]
    fn cargo_build_keeps_the_error_block_and_counts_by_code() {
        let c = extract(BUILD).unwrap();
        assert_eq!(c.kind, "cargo");
        assert!(c.text.contains("1 error block, 1 warning, 0 failed tests"), "{}", c.text);
        assert!(c.text.contains("error[E0308]: mismatched types") && c.text.contains("--> src/io/lib.rs:42:9"), "{}", c.text);
        assert!(c.text.contains("could not compile `app`"));
        assert!(!c.text.contains("Compiling a"));
    }

    #[test]
    fn cargo_test_lists_every_failed_test_with_its_panic() {
        let t = "running 4 tests\ntest a::ok_one ... ok\ntest a::bad_one ... FAILED\ntest b::bad_two ... FAILED\ntest b::ok_two ... ok\n\nfailures:\n\n---- a::bad_one stdout ----\nthread 'a::bad_one' panicked at src/a.rs:10:5:\nassertion `left == right` failed\n  left: 1\n right: 2\n\n---- b::bad_two stdout ----\nthread 'b::bad_two' panicked at src/b.rs:7:9:\nboom\n\nfailures:\n    a::bad_one\n    b::bad_two\n\ntest result: FAILED. 2 passed; 2 failed; 0 ignored\n";
        let c = extract(t).unwrap();
        assert!(c.text.contains("2 failed tests, 2 passed tests"), "{}", c.text);
        assert!(c.text.contains("  a::bad_one") && c.text.contains("  b::bad_two"));
        assert!(c.text.contains("panicked at src/a.rs:10:5") && c.text.contains("boom"), "{}", c.text);
        assert!(c.text.contains("test result: FAILED. 2 passed; 2 failed"));
    }

    #[test]
    fn pytest_names_the_failures_and_the_assertion() {
        let t = "============================= test session starts ==============================\ncollected 3 items\n\ntests/test_a.py .F.                                                     [100%]\n\n=================================== FAILURES ===================================\n__________________________________ test_sum ____________________________________\n\n    def test_sum():\n>       assert add(1, 2) == 4\nE       assert 3 == 4\nE        +  where 3 = add(1, 2)\n\ntests/test_a.py:5: AssertionError\n=========================== short test summary info ============================\nFAILED tests/test_a.py::test_sum - assert 3 == 4\n========================= 1 failed, 2 passed in 0.12s ==========================\n";
        let c = extract(t).unwrap();
        assert_eq!(c.kind, "pytest");
        assert!(c.text.contains("1 failed test,"), "{}", c.text);
        assert!(c.text.contains("tests/test_a.py::test_sum"), "{}", c.text);
        assert!(c.text.contains("assert 3 == 4"), "{}", c.text);
        assert!(c.text.contains("1 failed, 2 passed in 0.12s"));
    }

    #[test]
    fn go_and_tsc_and_jest_are_known() {
        let g = "--- FAIL: TestAdd (0.00s)\n    add_test.go:9: got 3, want 4\nFAIL\nFAIL\texample.com/m\t0.002s\n";
        let c = extract(g).unwrap();
        assert!(c.text.contains("1 failed test") && c.text.contains("TestAdd") && c.text.contains("add_test.go:9"), "{}", c.text);
        let t = "src/a.ts(3,5): error TS2322: Type 'string' is not assignable to type 'number'.\nsrc/b.ts(9,1): error TS2304: Cannot find name 'q'.\n";
        let c = extract(t).unwrap();
        assert!(c.text.contains("2 error blocks") && c.text.contains("TS2304"), "{}", c.text);
        let j = "FAIL src/a.test.js\n  ● adds numbers\n\n    expect(received).toBe(expected)\n\nTests:       1 failed, 3 passed, 4 total\n";
        let c = extract(j).unwrap();
        assert!(c.text.contains("adds numbers") && c.text.contains("Tests:       1 failed"), "{}", c.text);
    }

    #[test]
    fn unknown_formats_go_to_the_model() {
        assert!(extract("{\"id\": 1}\n{\"id\": 2}\n").is_none());
        assert!(extract("src/a.rs:12:    // TODO fix loop\nsrc/b.rs:3:    // TODO check lock\n").is_none());
    }

    #[test]
    fn a_clean_build_gets_its_last_lines() {
        let c = extract("   Compiling a v0.1.0\nwarning: unused import: `x`\n --> src/a.rs:1:5\n\n    Finished dev [unoptimized] target(s) in 3.2s\n").unwrap();
        assert!(c.text.contains("No error and no failed test found") && c.text.contains("Finished dev"), "{}", c.text);
    }
}
