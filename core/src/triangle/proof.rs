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
/// Seconds for the first test run. A mutant run gets three times the first run's time, at least `MUTANT_TIMEOUT`.
const BASE_TIMEOUT: Duration = Duration::from_secs(60);
const MUTANT_TIMEOUT: Duration = Duration::from_secs(20);
/// Seconds for all mutant runs together.
const MUTANT_BUDGET: Duration = Duration::from_secs(120);
/// A task folder larger than this is not copied.
const MAX_COPY_BYTES: u64 = 20 * 1024 * 1024;
const MAX_COPY_FILES: usize = 2000;
/// Characters of test output that go back to the worker or into the review.
const OUTPUT_CHARS: usize = 2000;
/// Characters of test files in the review input.
const TEST_CHARS: usize = 30_000;
/// Folders that never go into the copy: version control, caches and environments.
const SKIP_DIRS: &[&str] = &[".git", ".hg", ".penelope", "__pycache__", ".pytest_cache", ".mypy_cache", "node_modules", "venv", ".venv", "target"];

/// How one test run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Run {
    Pass(String),
    Fail(String),
    /// The run did not end in time. For a mutant this says nothing about the tests.
    Timeout,
}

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
    let files = copy_files(root)?;
    let tests: Vec<String> = files.iter().filter(|f| is_python_test(f)).cloned().collect();
    if tests.is_empty() {
        return None;
    }
    // A test that names the task folder by its absolute path would run the mutants against the person's files.
    let root_text = root.to_string_lossy();
    if tests.iter().any(|t| std::fs::read_to_string(root.join(t)).map(|x| x.contains(root_text.as_ref())).unwrap_or(false)) {
        return None;
    }
    let review_files = review_files(root, &files);
    let started = Instant::now();
    let base = run_in_copy(root, &files, &tests, None, BASE_TIMEOUT)?;
    let mutant_timeout = MUTANT_TIMEOUT.max(started.elapsed() * 3);
    let output = match base {
        Run::Pass(out) => out,
        Run::Fail(out) => return Some(Proof { passed: false, output: out, mutants: 0, survived: Vec::new(), review_files }),
        Run::Timeout => {
            let out = format!("The tests did not finish within {} seconds.", BASE_TIMEOUT.as_secs());
            return Some(Proof { passed: false, output: out, mutants: 0, survived: Vec::new(), review_files });
        }
    };
    let mut candidates = Vec::new();
    for f in files.iter().filter(|f| f.ends_with(".py") && !is_python_test(f) && !is_test_helper(f)) {
        let Ok(text) = std::fs::read_to_string(root.join(f)) else { continue };
        for (line, after) in mutate_lines(&text) {
            candidates.push((f.clone(), line, after));
        }
    }
    let started = Instant::now();
    let (mut ran, mut survived) = (0, Vec::new());
    for (file, line, after) in spread(&candidates, MAX_MUTANTS) {
        if started.elapsed() > MUTANT_BUDGET {
            break;
        }
        let Ok(original) = std::fs::read_to_string(root.join(&file)) else { continue };
        let mut lines: Vec<&str> = original.split('\n').collect();
        let before = lines[line].trim().to_string();
        lines[line] = &after;
        let mutated = lines.join("\n");
        // Each mutant runs in a fresh copy, so files the tests wrote in an earlier run cannot fail it.
        match run_in_copy(root, &files, &tests, Some((&file, &mutated)), mutant_timeout) {
            Some(Run::Fail(_)) => ran += 1,
            Some(Run::Pass(_)) => {
                ran += 1;
                survived.push(Mutant { file, line: line + 1, before, after: after.trim().to_string() });
            }
            Some(Run::Timeout) | None => {}
        }
    }
    Some(Proof { passed: true, output, mutants: ran, survived, review_files })
}

/// Copies the task folder to a fresh temporary folder, writes the mutant if there is one, runs the tests there and
/// removes the folder. `None` when the copy fails or Python does not start.
fn run_in_copy(root: &Path, files: &[String], tests: &[String], mutant: Option<(&str, &str)>, timeout: Duration) -> Option<Run> {
    let copy = TempCopy::new(root, files)?;
    if let Some((file, text)) = mutant {
        std::fs::write(copy.dir.join(file), text).ok()?;
    }
    run_tests(&copy.dir, tests, timeout)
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
    let mut in_text = false;
    for (i, line) in source.split('\n').enumerate() {
        let t = line.trim_start();
        // Lines inside a triple-quoted string are text. A line with an odd count of triple quotes opens or closes one.
        let triples = line.matches("\"\"\"").count() + line.matches("\'\'\'").count();
        let inside = in_text;
        if triples % 2 == 1 {
            in_text = !in_text;
        }
        if inside
            || t.is_empty()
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
/// counts as passed: files with plain asserts run them on import, and a failing assert gives exit code 1. The output
/// goes to a file, so a test that prints a lot cannot block on a full pipe. On Unix the run gets its own process
/// group, and the whole group is killed at the end, so no process a test started keeps running.
fn run_tests(dir: &Path, tests: &[String], timeout: Duration) -> Option<Run> {
    let log_path = dir.with_extension("log");
    let log = std::fs::File::create(&log_path).ok()?;
    let mut cmd = Command::new("python3");
    cmd.args(["-B", "-m", "unittest"])
        .args(tests)
        .current_dir(dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::null())
        .stdout(log.try_clone().ok()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().ok()?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if started.elapsed() > timeout => break None,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    kill_group(&mut child);
    let text = std::fs::read(&log_path).map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
    let _ = std::fs::remove_file(&log_path);
    let chars: Vec<char> = text.trim().chars().collect();
    let tail: String = chars[chars.len().saturating_sub(OUTPUT_CHARS)..].iter().collect();
    Some(match status {
        None => Run::Timeout,
        Some(s) if s.success() || s.code() == Some(5) => Run::Pass(tail),
        Some(_) => Run::Fail(tail),
    })
}

fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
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

/// The files that go into the copy: all files with hidden ones such as `.env`, without `SKIP_DIRS`. `None` when the
/// folder has more than `MAX_COPY_FILES` files or more than `MAX_COPY_BYTES` bytes.
fn copy_files(root: &Path) -> Option<Vec<String>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>, bytes: &mut u64) -> Option<()> {
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_symlink() || SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let path = e.path();
            if kind.is_dir() {
                walk(root, &path, out, bytes)?;
            } else if let Ok(rel) = path.strip_prefix(root) {
                *bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
                out.push(rel.to_string_lossy().to_string());
                if out.len() > MAX_COPY_FILES || *bytes > MAX_COPY_BYTES {
                    return None;
                }
            }
        }
        Some(())
    }
    let (mut files, mut bytes) = (Vec::new(), 0u64);
    walk(root, root, &mut files, &mut bytes)?;
    files.sort();
    Some(files)
}

/// A copy of the task folder that is removed when it goes out of scope.
struct TempCopy {
    dir: PathBuf,
}

impl TempCopy {
    fn new(root: &Path, files: &[String]) -> Option<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("penelope-proof-{}-{nanos}-{n}", std::process::id()));
        let copy = TempCopy { dir };
        std::fs::create_dir_all(&copy.dir).ok()?;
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
    fn docstring_lines_are_not_mutated() {
        let src = "def f(a, b):\n    \"\"\"Returns a and b\n    when x > 1\n    \"\"\"\n    return a and b\n";
        assert_eq!(mutate_lines(src), vec![(4, "    return a or b".into())]);
    }

    #[test]
    fn state_from_earlier_runs_large_output_and_hidden_files_do_not_decide_a_mutant() {
        // The test writes a file and fails when it already exists, prints 200 KB and reads `.env`.
        let code = "def adult(age):\n    return age >= 18\n\ndef positive(x):\n    return x > 0\n\ndef add(a, b):\n    return a + b\n\ndef both(a, b):\n    return a and b\n";
        let tests = "import os\nfrom m import adult, positive, add, both\nassert not os.path.exists(\"state.txt\")\nopen(\"state.txt\", \"w\").write(\"x\")\nprint(\"y\" * 200000)\nassert open(\".env\").read() == \"K=1\"\nassert adult(18)\nassert not positive(0)\nassert add(2, 3) == 5\nassert both(True, False) is False\nassert both(True, True) is True\n";
        let dir = folder(&[("m.py", code), ("tests/test_m.py", tests), (".env", "K=1")]);
        let p = prove(&dir).expect("python3 runs");
        assert!(p.passed, "{}", p.output);
        assert_eq!((p.mutants, p.survived.len()), (4, 0));
        assert!(!dir.join("state.txt").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_mutant_that_hangs_counts_as_not_run() {
        let code = "import time\n\ndef wait(n):\n    while n > 0:\n        n = n - 1\n    return n\n";
        let dir = folder(&[("m.py", code), ("test_m.py", "from m import wait\nassert wait(3) == 0\n")]);
        let p = prove(&dir).unwrap();
        assert!(p.passed);
        // `n > 0` to `n >= 0` ends at -1 and is caught. `n - 1` to `n + 1` never ends and is not counted.
        assert_eq!((p.mutants, p.survived.len()), (1, 0));
        assert!(!p.proven());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_test_that_names_the_task_folder_gives_no_proof() {
        let dir = folder(&[("m.py", "x = 1\n")]);
        std::fs::write(dir.join("test_m.py"), format!("open(\"{}/out.txt\", \"w\")\n", dir.display())).unwrap();
        assert_eq!(prove(&dir), None);
        let _ = std::fs::remove_dir_all(dir);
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
