#!/usr/bin/env python3
"""Check one SWE-bench Lite task in a prepared repo.

The model saw the issue and the repo, not the test patch. This script applies the test patch, runs every
FAIL_TO_PASS test and then every PASS_TO_PASS test with the environment of the repo and version, and takes
the test patch back. Exit 0 means resolved. Exit 2 is an infrastructure problem, not a model failure.

Environment:
  SWEBENCH_SPECS   default ~/.cache/penelope/swebench/specs.json
  SWEBENCH_ENVS    default ~/.cache/penelope/swebench/envs.json
"""
import json
import os
import shlex
import shutil
import subprocess
import sys
from pathlib import Path

CACHE = Path(os.environ.get("SWEBENCH_CACHE", "~/.cache/penelope/swebench")).expanduser()
SPECS = Path(os.environ.get("SWEBENCH_SPECS", CACHE / "specs.json")).expanduser()
ENVS = Path(os.environ.get("SWEBENCH_ENVS", CACHE / "envs.json")).expanduser()


def run(args, cwd, env=None, text=None):
    return subprocess.run(args, cwd=str(cwd), env=env, input=text, text=True, capture_output=True)


def copy_extensions(build: Path, repo: Path):
    """Compiled repos keep their .so files in the build worktree; the task worktree gets a fresh checkout."""
    if not build.is_dir():
        return
    for pattern in ("*.so", "*_version.py"):
        for f in build.rglob(pattern):
            rel = f.relative_to(build)
            dest = repo / rel
            if not dest.exists():
                dest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(f, dest)


def patch_paths(patch):
    """Every file the test patch names, old and new side, without /dev/null."""
    paths = []
    for line in patch.splitlines():
        for prefix in ("--- a/", "+++ b/"):
            if line.startswith(prefix):
                path = line[len(prefix):].split("\t")[0].strip()
                if path and path not in paths:
                    paths.append(path)
    return paths


def reset_test_files(repo, paths):
    """Like the SWE-bench harness: the test files go back to the base commit before the test patch applies.

    A model may have edited or added a test file the patch touches. Its version is saved and restored afterwards,
    so the check never loses work and never counts that case as infra."""
    saved = {}
    for rel in paths:
        f = repo / rel
        saved[rel] = f.read_bytes() if f.is_file() else None
        tracked = run(["git", "cat-file", "-e", "HEAD:" + rel], repo).returncode == 0
        if tracked:
            run(["git", "checkout", "HEAD", "--", rel], repo)
        elif f.is_file():
            f.unlink()
    return saved


def restore_test_files(repo, saved):
    for rel, data in saved.items():
        f = repo / rel
        if data is None:
            if f.is_file():
                f.unlink()
        else:
            f.parent.mkdir(parents=True, exist_ok=True)
            f.write_bytes(data)


def directive(test, repo):
    """Django lists a unittest as `test_name (module.Class)`; runtests.py wants `module.Class.test_name`."""
    if repo == "django/django" and " (" in test and test.rstrip().endswith(")"):
        name, rest = test.split(" (", 1)
        return rest[:-1] + "." + name
    return test


def venv_pytest(cmd):
    """`pytest` on PATH may be the console script of another Python or of a newer build; `python -m pytest` stays in the venv."""
    if cmd == "pytest" or cmd.startswith("pytest "):
        return "python -m " + cmd
    return cmd


def django_directives(patch):
    """Like SWE-bench: Django runs the test modules the test patch touches, tests/a/b.py becomes a.b."""
    out = []
    for path in patch_paths(patch):
        if path.startswith("tests/") and path.endswith(".py"):
            mod = path[len("tests/"):-len(".py")].replace("/", ".")
            if mod not in out:
                out.append(mod)
    return out


PASSED = ("ok", "skipped", "expected")
F2P_PASSED = ("ok", "expected")


def keep_worst(status, name, word):
    """Two tests can share a docstring line. A passing word never hides a failing one under the same name."""
    if status.get(name) in ("FAIL", "ERROR") and word not in ("FAIL", "ERROR"):
        return
    status[name] = word


def unittest_statuses(log):
    """Status word per test from a unittest log with verbosity 2.

    A test with a docstring prints `test_x (mod.Class)` and then `first docstring line ... ok`. SWE-bench names such
    a test by its docstring line, so both names get the status."""
    status = {}
    prev = ""
    for line in log.splitlines():
        if " ... " in line:
            name, _, rest = line.rpartition(" ... ")
            name = name.strip()
            word = rest.strip().split(" ")[0] if rest.strip() else ""
            if word:
                keep_worst(status, name, word)
                if prev.endswith(")") and " (" in prev and " ... " not in prev:
                    keep_worst(status, prev.strip(), word)
        prev = line
    return status


def main():
    if len(sys.argv) != 2:
        print("usage: swebench_check.py INSTANCE_ID")
        return 2
    iid = sys.argv[1]
    try:
        specs = json.loads(SPECS.read_text())
        envs = json.loads(ENVS.read_text())
    except Exception as e:
        print("infra: cannot read specs or envs: {}".format(e))
        return 2
    spec = specs.get(iid)
    if not spec:
        print("infra: no spec for {}".format(iid))
        return 2
    key = spec["repo"].replace("/", "__") + "-" + spec.get("version", "")
    env = envs.get(key)
    if not env or not env.get("venv"):
        print("infra: no environment for {}".format(key))
        return 2
    venv = Path(env["venv"])
    build = Path(env.get("build", ""))
    if not (venv / "bin" / "python").is_file():
        print("infra: no python at {}".format(venv / "bin" / "python"))
        return 2
    repo = Path.cwd()
    copy_extensions(build, repo)
    cmd = env.get("test_cmd") or "python -m pytest -q"
    if spec["repo"] == "sphinx-doc/sphinx":
        cmd = "pytest -rA"
    cmd = venv_pytest(cmd)
    patch = spec["test_patch"]
    saved = reset_test_files(repo, patch_paths(patch))
    applied = run(["git", "apply", "--whitespace=nowarn", "-"], repo, text=patch)
    if applied.returncode != 0:
        restore_test_files(repo, saved)
        print("infra: the test patch did not apply")
        print(applied.stderr[-1200:])
        return 2
    envp = os.environ.copy()
    envp["PATH"] = str(venv / "bin") + os.pathsep + envp.get("PATH", "")
    # Some repos keep the package under src/ or lib/; the task worktree must win over the build install.
    roots = [str(repo / "src"), str(repo / "lib"), str(repo)]
    envp["PYTHONPATH"] = os.pathsep.join(roots) + os.pathsep + envp.get("PYTHONPATH", "")
    if "-m pytest" in cmd and run([str(venv / "bin" / "python"), "-c", "import pytest"], repo, env=envp).returncode != 0:
        run(["git", "apply", "-R", "--whitespace=nowarn", "-"], repo, text=patch)
        restore_test_files(repo, saved)
        print("infra: pytest is missing in {}".format(venv))
        return 2
    failed = []
    try:
        if spec["repo"] == "django/django":
            failed = django_failures(cmd, patch, spec, repo, envp)
        elif "-m pytest" in cmd:
            failed = pytest_failures(cmd, patch, spec, repo, envp)
        else:
            failed = per_test_failures(cmd, spec, repo, envp)
    finally:
        run(["git", "apply", "-R", "--whitespace=nowarn", "-"], repo, text=patch)
        restore_test_files(repo, saved)
    return report(failed, spec)


def django_failures(cmd, patch, spec, repo, envp):
    """One run over the touched test modules; every FAIL_TO_PASS and PASS_TO_PASS name must show a passing status."""
    mods = django_directives(patch)
    r = run(["bash", "-c", cmd + " " + " ".join(shlex.quote(m) for m in mods)], repo, env=envp)
    log = r.stdout + r.stderr
    status = unittest_statuses(log)
    failed = []
    for test, ok in [(t, F2P_PASSED) for t in spec.get("fail_to_pass", [])] + \
                    [(t, PASSED) for t in spec.get("pass_to_pass", [])]:
        word = status.get(test.strip())
        if word not in ok:
            failed.append((test, "status: {}".format(word or "not in the log")))
    if failed:
        failed[0] = (failed[0][0], failed[0][1] + "\n" + log[-800:])
    return failed


def pytest_statuses(log):
    """Like the SWE-bench log parser: a `-rA` summary line is `STATUS name ...` and the name ends at the first space.

    SWE-bench cuts parametrized ids with spaces the same way, so the names match its FAIL_TO_PASS lists."""
    status = {}
    for line in log.splitlines():
        parts = line.replace(" - ", " ").split()
        if len(parts) >= 2 and parts[0] in ("PASSED", "FAILED", "ERROR", "SKIPPED", "XFAIL", "XPASS"):
            status[parts[1]] = parts[0]
    return status


def pytest_failures(cmd, patch, spec, repo, envp):
    """One run over the test files of the test patch. FAIL_TO_PASS must pass; PASS_TO_PASS may also be skipped."""
    files = [p for p in patch_paths(patch) if p.endswith(".py") and (repo / p).is_file()]
    if "-rA" not in cmd.split():
        cmd += " -rA"
    r = run(["bash", "-c", cmd + " " + " ".join(shlex.quote(f) for f in files)], repo, env=envp)
    log = r.stdout + r.stderr
    status = pytest_statuses(log)
    failed = []
    for test in spec.get("fail_to_pass", []):
        if status.get(test) not in ("PASSED", "XFAIL"):
            failed.append((test, "status: {}".format(status.get(test) or "not in the log")))
    for test in spec.get("pass_to_pass", []):
        if status.get(test) not in ("PASSED", "XFAIL", "SKIPPED"):
            failed.append((test, "status: {}".format(status.get(test) or "not in the log")))
    if failed:
        failed[0] = (failed[0][0], failed[0][1] + "\n" + log[-800:])
    return failed


def per_test_failures(cmd, spec, repo, envp):
    failed = []
    for raw in spec.get("fail_to_pass", []):
        test = directive(raw, spec["repo"])
        r = run(["bash", "-c", cmd + " " + shlex.quote(test)], repo, env=envp)
        if r.returncode != 0:
            failed.append((test, (r.stdout + r.stderr)[-800:]))
    if not failed and spec.get("pass_to_pass"):
        joined = " ".join(shlex.quote(directive(t, spec["repo"])) for t in spec["pass_to_pass"])
        r = run(["bash", "-c", cmd + " " + joined], repo, env=envp)
        if r.returncode != 0:
            failed.append(("pass_to_pass", (r.stdout + r.stderr)[-800:]))
    return failed


def report(failed, spec):
    if failed:
        print("FAIL: {} of {} tests or test groups failed".format(len(failed), len(spec.get("fail_to_pass", [])) + 1))
        for test, out in failed[:3]:
            print(test)
            print(out)
        return 1
    print("PASS: {} fail-to-pass and {} pass-to-pass tests".format(
        len(spec.get("fail_to_pass", [])), len(spec.get("pass_to_pass", []))))
    return 0


if __name__ == "__main__":
    sys.exit(main())
