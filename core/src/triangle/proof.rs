//! Evidence for the finish step that costs no model tokens: the worker's own tests and a small mutation run.
//!
//! In twp5 (18.12.2026) the review on the main model read every file of the task folder, 10,700 input tokens per
//! call, 0.178 EUR of 0.546 EUR per round. Tests are shorter than the code and decide the task. Penelope runs the
//! worker's tests in a copy of the task folder, then changes one operator at a time in the code (a mutant) and runs
//! them again. Tests that fail on every mutant check the code they cover. The review then reads the tests and an
//! outline of the code, plus the mutants the tests missed.
//!
//! Everything runs in a temporary copy: the person's files are never changed. No model is called, so the step works
//! the same with local and cloud models. Only Python projects are covered for now; other projects keep the full review.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Mutants per task. Each one costs one test run.
const MAX_MUTANTS: usize = 8;
/// Below this many mutants the run says too little about the tests, and the review still runs.
pub const MIN_MUTANTS: usize = 4;
/// Seconds for the first test run and for each mutant run.
const BASE_TIMEOUT: Duration = Duration::from_secs(60);
const MUTANT_TIMEOUT: Duration = Duration::from_secs(20);
/// Seconds for all mutant runs together.
const MUTANT_BUDGET: Duration = Duration::from_secs(120);
/// A task folder larger than this is not copied.
const MAX_COPY_BYTES: u64 = 50 * 1024 * 1024;
const MAX_COPY_FILES: usize = 2000;
/// Characters of test output that go back to the worker or into the review.
const OUTPUT_CHARS: usize = 2000;
/// Characters of test files in the review input.
const TEST_CHARS: usize = 30_000;

/// One changed line of code that the tests did not notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mutant {
    pub file: String,
    pub line: usize,
    pub before: String,
    pub after: String,
}

/// What the worker's tests showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    pub passed: bool,
    pub output: String,
    /// Mutants that ran. Zero when the tests failed.
    pub mutants: usize,
    pub survived: Vec<Mutant>,
    /// Review input: the test files in full and an outline of every other Python file.
    pub review_files: String,
}

impl Proof {
    /// The tests pass and failed on every one of at least `MIN_MUTANTS` mutants.
    pub fn proven(&self) -> bool {
        self.passed && self.mutants >= MIN_MUTANTS && self.survived.is_empty()
    }
}

/// Runs the worker's Python tests and the mutants in a copy of `root`. `None` when the folder has no Python test
/// file, is too large to copy, or Python does not start: the review then reads the whole folder as before.
pub fn prove(root: &Path) -> Option<Proof> {
    let files = list_files(root);
    let tests: Vec<&String> = files.iter().filter(|f| is_python_test(f)).collect();
    if tests.is_empty() {
        return None;
    }
    let copy = TempCopy::new(root, &files)?;
    let test_args: Vec<String> = tests.iter().map(|s| s.to_string()).collect();
    let base = run_tests(&copy.dir, &test_args, BASE_TIMEOUT)?;
    let review_files = review_files(root, &files);
    if !base.0 {
        return Some(Proof { passed: false, output: base.1, mutants: 0, survived: Vec::new(), review_files });
    }
    let sources: Vec<&String> = files.iter().filter(|f| f.ends_with(".py") && !is_python_test(f) && !is_test_helper(f)).collect();
    let mut candidates = Vec::new();
    for f in &sources {
        let Ok(text) = std::fs::read_to_string(root.join(f)) else { continue };
        for (line, after) in mutate_lines(&text) {
            candidates.push((f.to_string(), line, after));
        }
    }
    let picked = spread(&candidates, MAX_MUTANTS);
    let started = Instant::now();
    let (mut ran, mut survived) = (0, Vec::new());
    for (file, line, after) in picked {
        if started.elapsed() > MUTANT_BUDGET {
            break;
        }
        let path = copy.dir.join(&file);
        let Ok(original) = std::fs::read_to_string(&path) else { continue };
        let mut lines: Vec<&str> = original.split('\n').collect();
        let before = lines[line].to_string();
        lines[line] = &after;
        if std::fs::write(&path, lines.join("\n")).is_err() {
            continue;
        }
        let res = run_tests(&copy.dir, &test_args, MUTANT_TIMEOUT);
        let _ = std::fs::write(&path, &original);
        ran += 1;
        // A timeout or a crash counts as a failing test: the change was noticed.
        if matches!(res, Some((true, _))) {
            survived.push(Mutant { file, line: line + 1, before: before.trim().to_string(), after: after.trim().to_string() });
        }
    }
    Some(Proof { passed: true, output: base.1, mutants: ran, survived, review_files })
}

/// `tests/test_x.py`, `test_x.py` and `x_test.py`.
pub fn is_python_test(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
}

fn is_test_helper(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name == "conftest.py" || name == "setup.py" || rel.starts_with("tests/") || rel.contains("/tests/")
}

/// Line changes that keep the code valid: one comparison, arithmetic, boolean or logic operator per line. Lines with
/// quotes, comments, imports, decorators and headers are skipped, so no change lands inside a string.
pub fn mutate_lines(source: &str) -> Vec<(usize, String)> {
    const SWAPS: &[(&str, &str)] = &[
        (" == ", " != "),
        (" != ", " == "),
        (" <= ", " < "),
        (" >= ", " > "),
        (" < ", " <= "),
        (" > ", " >= "),
        (" + ", " - "),
        (" - ", " + "),
        (" and ", " or "),
        (" or ", " and "),
    ];
    let mut out = Vec::new();
    for (i, line) in source.split('\n').enumerate() {
        let t = line.trim_start();
        if t.is_empty()
            || t.starts_with('#')
            || t.starts_with("import ")
            || t.starts_with("from ")
            || t.starts_with('@')
            || t.starts_with("def ")
            || t.starts_with("async def ")
            || t.starts_with("class ")
            || line.contains('"')
            || line.contains('\'')
            || line.contains('#')
        {
            continue;
        }
        if let Some((a, b)) = SWAPS.iter().find(|(a, _)| line.contains(a)) {
            out.push((i, line.replacen(a, b, 1)));
        } else if let Some(m) = swap_word(line, "True", "False").or_else(|| swap_word(line, "False", "True")) {
            out.push((i, m));
        }
    }
    out
}

fn swap_word(line: &str, from: &str, to: &str) -> Option<String> {
    let pos = line.match_indices(from).find(|(p, _)| {
        let before = line[..*p].chars().last();
        let after = line[p + from.len()..].chars().next();
        let word = |c: Option<char>| c.map(|c| c.is_alphanumeric() || c == '_').unwrap_or(false);
        !word(before) && !word(after)
    })?;
    let mut s = line.to_string();
    s.replace_range(pos.0..pos.0 + from.len(), to);
    Some(s)
}

/// Up to `n` items spread evenly over the list, so every file and both ends of a file get mutants.
fn spread<T: Clone>(items: &[T], n: usize) -> Vec<T> {
    if items.len() <= n {
        return items.to_vec();
    }
    (0..n).map(|k| items[k * items.len() / n].clone()).collect()
}

/// Runs `python3 -m unittest` on the test files. `None` when Python does not start. Exit code 5 ("no tests ran")
/// counts as passed: files with plain asserts run them on import, and a failing assert gives exit code 1.
fn run_tests(dir: &Path, tests: &[String], timeout: Duration) -> Option<(bool, String)> {
    let mut child = Command::new("python3")
        .args(["-B", "-m", "unittest"])
        .args(tests)
        .current_dir(dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return None,
        }
    };
    let out = child.wait_with_output().ok();
    let text = out
        .map(|o| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
        .unwrap_or_default();
    let tail: String = {
        let chars: Vec<char> = text.trim().chars().collect();
        chars[chars.len().saturating_sub(OUTPUT_CHARS)..].iter().collect()
    };
    match status {
        None => Some((false, format!("The tests did not finish within {} seconds.", timeout.as_secs()))),
        Some(s) => Some((s.success() || s.code() == Some(5), tail)),
    }
}

/// The review input: each test file in full, each other Python file as an outline of its `def`, `class` and
/// top-level lines. The other files are listed by name.
fn review_files(root: &Path, files: &[String]) -> String {
    let mut out = String::new();
    for f in files.iter().filter(|f| is_python_test(f)) {
        let Ok(text) = std::fs::read_to_string(root.join(f)) else { continue };
        if out.len() + text.len() > TEST_CHARS {
            out.push_str(&format!("=== {f} === (not shown, test files too long)\n"));
            continue;
        }
        out.push_str(&format!("=== {f} (test) ===\n{text}\n"));
    }
    for f in files.iter().filter(|f| !is_python_test(f)) {
        if !f.ends_with(".py") {
            out.push_str(&format!("=== {f} (not shown) ===\n"));
            continue;
        }
        let Ok(text) = std::fs::read_to_string(root.join(f)) else { continue };
        out.push_str(&format!("=== {f} (outline) ===\n{}\n", outline(&text)));
    }
    out
}

/// The `def` and `class` lines, top-level statements and `raise` lines of a Python file.
pub fn outline(source: &str) -> String {
    source
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            let top = !l.starts_with(' ') && !l.starts_with('\t') && !t.is_empty();
            top || t.starts_with("def ") || t.starts_with("async def ") || t.starts_with("class ") || t.starts_with("raise ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn list_files(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    super::finish::collect_files(root, root, &mut files);
    files.sort();
    files
}

/// A copy of the task folder that is removed when it goes out of scope.
struct TempCopy {
    dir: PathBuf,
}

impl TempCopy {
    fn new(root: &Path, files: &[String]) -> Option<Self> {
        if files.len() > MAX_COPY_FILES {
            return None;
        }
        let total: u64 = files.iter().filter_map(|f| std::fs::metadata(root.join(f)).ok()).map(|m| m.len()).sum();
        if total > MAX_COPY_BYTES {
            return None;
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("penelope-proof-{}-{nanos}", std::process::id()));
        let copy = TempCopy { dir };
        for f in files {
            let to = copy.dir.join(f);
            std::fs::create_dir_all(to.parent()?).ok()?;
            std::fs::copy(root.join(f), &to).ok()?;
        }
        Some(copy)
    }
}

impl Drop for TempCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(files: &[(&str, &str)]) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("proof-test-{}-{nanos}", std::process::id()));
        for (p, body) in files {
            let path = dir.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        dir
    }

    #[test]
    fn mutants_skip_strings_comments_and_headers() {
        let src = "import os\ndef f(a, b):\n    if a < b:\n        return a + b\n    s = \"a < b\"\n    # a == b\n    return True\n";
        let m = mutate_lines(src);
        assert_eq!(m, vec![(2, "    if a <= b:".into()), (3, "        return a - b".into()), (6, "    return False".into())]);
    }

    #[test]
    fn true_inside_a_word_is_not_swapped() {
        assert_eq!(swap_word("x = TrueValue", "True", "False"), None);
        assert_eq!(swap_word("x = not True", "True", "False"), Some("x = not False".into()));
    }

    #[test]
    fn spread_keeps_both_ends() {
        let v: Vec<usize> = (0..20).collect();
        assert_eq!(spread(&v, 4), vec![0, 5, 10, 15]);
        assert_eq!(spread(&v[..3], 4), vec![0, 1, 2]);
    }

    #[test]
    fn the_outline_keeps_names_and_raises_and_drops_bodies() {
        let src = "LIMIT = 3\nclass C:\n    def m(self, x):\n        y = x * 2\n        raise ValueError(x)\n";
        assert_eq!(outline(src), "LIMIT = 3\nclass C:\n    def m(self, x):\n        raise ValueError(x)");
    }

    #[test]
    fn a_folder_without_python_tests_gives_no_proof() {
        let dir = folder(&[("a.py", "x = 1\n")]);
        assert_eq!(prove(&dir), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn strong_tests_catch_every_mutant_and_the_original_files_stay() {
        let code = "def adult(age):\n    return age >= 18\n\ndef positive(x):\n    return x > 0\n\ndef add(a, b):\n    return a + b\n\ndef both(a, b):\n    return a and b\n";
        let tests = "from m import adult, positive, add, both\nassert adult(18)\nassert not positive(0)\nassert add(2, 3) == 5\nassert both(True, False) is False\nassert both(True, True) is True\n";
        let dir = folder(&[("m.py", code), ("tests/test_m.py", tests)]);
        let p = prove(&dir).expect("python3 runs");
        assert!(p.passed, "{}", p.output);
        assert_eq!(p.mutants, 4);
        assert!(p.survived.is_empty(), "{:?}", p.survived);
        assert!(p.proven());
        assert_eq!(std::fs::read_to_string(dir.join("m.py")).unwrap(), code);
        assert!(p.review_files.contains("=== m.py (outline) ===\ndef adult(age):"));
        assert!(p.review_files.contains("=== tests/test_m.py (test) ===\nfrom m import"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn weak_tests_leave_mutants_and_failing_tests_skip_the_mutants() {
        let code = "def adult(age):\n    return age >= 18\n\ndef positive(x):\n    return x > 0\n";
        let weak = folder(&[("m.py", code), ("test_m.py", "from m import adult, positive\nassert adult(30)\nassert positive(5)\n")]);
        let p = prove(&weak).unwrap();
        assert!(p.passed);
        assert_eq!(p.mutants, 2);
        assert_eq!(p.survived.len(), 2);
        assert_eq!((p.survived[0].line, p.survived[0].after.as_str()), (2, "return age > 18"));
        assert!(!p.proven());
        let red = folder(&[("m.py", code), ("test_m.py", "from m import adult\nassert adult(3)\n")]);
        let p = prove(&red).unwrap();
        assert!(!p.passed);
        assert_eq!(p.mutants, 0);
        assert!(p.output.contains("AssertionError"), "{}", p.output);
        let _ = std::fs::remove_dir_all(weak);
        let _ = std::fs::remove_dir_all(red);
    }
}
