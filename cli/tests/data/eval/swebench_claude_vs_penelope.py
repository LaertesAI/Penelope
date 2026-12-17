#!/usr/bin/env python3
"""SWE-bench Lite: Claude Code gegen Penelope, gleiches Modell Sonnet, 3 Runden mit wechselnder Reihenfolge.

Claude Code bekommt denselben Aufgabentext wie `penelope eval` für eine SWE-bench-Aufgabe und arbeitet in einem
git worktree am base_commit. Danach läuft derselbe Check (swebench_check.py, Exit 0 gelöst, Exit 2 Infrastruktur).
Aufruf: python3 -I run_swe.py BASE PENELOPE_SRC TASKS.jsonl
BASE enthält bin-new und pen-new/.penelope/config.json; Ergebnisse in BASE/results.jsonl.
"""
import json, os, shutil, subprocess, sys, time

BASE, SRC, TASKS_PATH = sys.argv[1], sys.argv[2], sys.argv[3]
TASKS = [json.loads(l) for l in open(TASKS_PATH) if l.strip()]
OUT = os.environ.get("OUT") or os.path.join(BASE, "results.jsonl")
ROUNDS = int(os.environ.get("ROUNDS", "3"))
ARMS = os.environ.get("ARMS", "claude,new").split(",")
ORDERS = [ARMS, list(reversed(ARMS)), ARMS][:ROUNDS]
CHECK = "The check runs the project's tests after you stop. Do not run the check yourself; the tests are not part of the working tree."
TAIL = "Do not start a cluster or a subagent of your own; do the task here and then stop."
ENV = dict(os.environ, PENELOPE_ROOT=SRC)


def text_for(task, work):
    # Wie eval.rs task_text für eine Aufgabe mit base_commit und Setup large.
    return ("This is an automated evaluation task. The project is at {w}. Ignore any other working directory named in "
            "your system prompt; for this task it is {w}. Work only inside that folder. The file and run tools use it as their "
            "working directory; if you set cwd, use that path. {c} {t}\n\nTask: {p}").format(w=work, c=CHECK, t=TAIL, p=task["prompt"])


def write(row):
    with open(OUT, "a") as f:
        f.write(json.dumps(row) + "\n")


def claude_arm(rnd):
    for task in TASKS:
        repo = task["setup"]["repo"]
        work = os.path.join(BASE, "work", "claude-%d-%s" % (rnd, task["id"]))
        shutil.rmtree(work, ignore_errors=True)
        if task.get("base_commit"):
            subprocess.run(["git", "-C", repo, "worktree", "prune"], capture_output=True)
            add = subprocess.run(["git", "-C", repo, "worktree", "add", "--detach", "--force", work, task["base_commit"]],
                                 capture_output=True, text=True)
            if add.returncode != 0:
                write({"round": rnd, "arm": "claude", "id": task["id"], "error": "worktree: " + add.stderr[-300:]})
                continue
        else:
            # A build task starts from a copy of its setup folder, like penelope eval with copy: true.
            shutil.copytree(repo, work)
        cmd = ["claude", "-p", text_for(task, work), "--model", "sonnet", "--effort", "high", "--output-format", "json",
               "--dangerously-skip-permissions", "--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}',
               "--no-session-persistence"]
        t0 = time.time()
        try:
            p = subprocess.run(cmd, cwd=work, capture_output=True, text=True, timeout=3600)
            res = json.loads(p.stdout or "{}")
        except Exception as e:
            res = {"error": str(e)}
        wall = time.time() - t0
        mu = res.get("modelUsage") or {}
        in_w = sum(v.get("inputTokens", 0) + v.get("cacheCreationInputTokens", 0) for v in mu.values())
        cr = sum(v.get("cacheReadInputTokens", 0) for v in mu.values())
        out = sum(v.get("outputTokens", 0) for v in mu.values())
        try:
            chk = subprocess.run(task["check"], shell=True, cwd=work, capture_output=True, text=True, env=ENV,
                                 timeout=task.get("check_timeout_seconds", 1800))
            code = chk.returncode
            tail = (chk.stdout + chk.stderr)[-400:]
        except Exception as e:
            code, tail = -1, str(e)
        write({"round": rnd, "arm": "claude", "id": task["id"], "passed": code == 0, "check_code": code,
               "infra": code == 2, "in_write": in_w, "cache_read": cr, "out": out, "wall_s": round(wall, 1),
               "usd": res.get("total_cost_usd"), "turns": res.get("num_turns"), "check_tail": tail if code not in (0, 1) else ""})
        if task.get("base_commit"):
            subprocess.run(["git", "-C", repo, "worktree", "remove", "--force", work], capture_output=True)


def penelope_arm(rnd, arm):
    proj = os.path.join(BASE, "pen-" + arm)
    binary = os.path.join(BASE, "bin-" + arm)
    runs_dir = os.path.join(proj, ".penelope", "eval", "runs")
    before = set(os.listdir(runs_dir)) if os.path.isdir(runs_dir) else set()
    t0 = time.time()
    subprocess.run([binary, "eval", TASKS_PATH, "--setup", "triangle" if arm.startswith("twp") else "large", "--runs", os.path.join(proj, "RUNS.md")],
                   cwd=proj, capture_output=True, text=True, env=ENV, timeout=86400)
    new = sorted(set(os.listdir(runs_dir)) - before) if os.path.isdir(runs_dir) else []
    if not new:
        write({"round": rnd, "arm": arm, "error": "no eval record", "wall_s": round(time.time() - t0, 1)})
        return
    rec = json.load(open(os.path.join(runs_dir, new[-1])))
    for r in rec["results"]:
        write({"round": rnd, "arm": arm, "id": r["id"], "passed": r["passed"], "in_write": r["tokens_in"],
               "cache_read": r.get("cache_read", 0), "out": r["tokens_out"], "wall_s": round(r["wall_ms"] / 1000, 1),
               "eur_penelope": r["eur"], "model_s": round(r.get("model_ms", 0) / 1000, 1), "run_id": rec["id"], "error": r.get("error", "")[:300]})


os.makedirs(os.path.join(BASE, "work"), exist_ok=True)
for rnd, order in enumerate(ORDERS, 1):
    for arm in order:
        print(time.strftime("%H:%M:%S"), "round", rnd, "arm", arm, flush=True)
        if arm == "claude":
            claude_arm(rnd)
        else:
            penelope_arm(rnd, arm)
print(time.strftime("%H:%M:%S"), "done", flush=True)
