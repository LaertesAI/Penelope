#!/usr/bin/env python3
"""Claude Code gegen Penelope (main) gegen Penelope (neu), gleiches Modell Sonnet, 10 schwere Aufgaben, 3 Runden.

Reihenfolge der Arme je Runde wechselt (C M N / N M C / M C N), damit kein Arm immer den warmen Cache erbt.
Jede Zeile in results.jsonl: round, arm, id, passed, in_write, cache_read, out, wall_s, usd (nur Claude).
Aufruf: python3 -I run_ab.py BASE   (BASE = Ordner mit tasks10.jsonl, hard_repo, bin-main, bin-new, pen-main/, pen-new/)
"""
import json, os, shutil, subprocess, sys, tempfile, time

BASE = sys.argv[1]
TASKS = [json.loads(l) for l in open(os.path.join(BASE, "tasks10.jsonl")) if l.strip()]
REPO = os.path.join(BASE, "hard_repo")
OUT = os.path.join(BASE, "results.jsonl")
ORDERS = [["claude", "main", "new"], ["new", "main", "claude"], ["main", "claude", "new"]]
HIDDEN = "A hidden check runs after you stop. You are not told what it is; make the result satisfy the task as written."
TAIL = "Do not start a cluster or a subagent of your own; do the task here and then stop."


def text_for(task, work):
    # Derselbe Text, den penelope eval mit --hide-check für das Setup large baut (eval.rs task_text).
    return ("This is an automated evaluation task. The project is at {w}. Ignore any other working directory named in "
            "your system prompt; for this task it is {w}. Work only inside that folder. The file and run tools use it as their "
            "working directory; if you set cwd, use that path. {c} {t}\n\nTask: {p}").format(w=work, c=HIDDEN, t=TAIL, p=task["prompt"])


def write(row):
    with open(OUT, "a") as f:
        f.write(json.dumps(row) + "\n")


def claude_arm(rnd):
    for task in TASKS:
        tmp = tempfile.mkdtemp(prefix="ab-claude-", dir=os.path.join(BASE, "work"))
        work = os.path.join(tmp, "repo")
        shutil.copytree(REPO, work, symlinks=False)
        cmd = ["claude", "-p", text_for(task, work), "--model", "sonnet", "--effort", "high", "--output-format", "json",
               "--dangerously-skip-permissions", "--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}',
               "--no-session-persistence"]
        t0 = time.time()
        try:
            p = subprocess.run(cmd, cwd=work, capture_output=True, text=True, timeout=900)
            res = json.loads(p.stdout or "{}")
        except Exception as e:
            res = {"error": str(e)}
        wall = time.time() - t0
        mu = res.get("modelUsage") or {}
        if mu:
            in_w = sum(v.get("inputTokens", 0) + v.get("cacheCreationInputTokens", 0) for v in mu.values())
            cr = sum(v.get("cacheReadInputTokens", 0) for v in mu.values())
            out = sum(v.get("outputTokens", 0) for v in mu.values())
        else:
            u = res.get("usage") or {}
            in_w = u.get("input_tokens", 0) + u.get("cache_creation_input_tokens", 0)
            cr = u.get("cache_read_input_tokens", 0)
            out = u.get("output_tokens", 0)
        chk = subprocess.run(task["check"], shell=True, cwd=work, capture_output=True, text=True,
                             timeout=task.get("check_timeout_seconds", 60))
        write({"round": rnd, "arm": "claude", "id": task["id"], "passed": chk.returncode == 0, "in_write": in_w,
               "cache_read": cr, "out": out, "wall_s": round(wall, 1), "usd": res.get("total_cost_usd"),
               "turns": res.get("num_turns"), "models": sorted(mu.keys())})
        shutil.rmtree(tmp, ignore_errors=True)


def penelope_arm(rnd, arm):
    proj = os.path.join(BASE, "pen-" + arm)
    binary = os.path.join(BASE, "bin-" + arm)
    runs_dir = os.path.join(proj, ".penelope", "eval", "runs")
    before = set(os.listdir(runs_dir)) if os.path.isdir(runs_dir) else set()
    t0 = time.time()
    subprocess.run([binary, "eval", os.path.join(BASE, "tasks10.jsonl"), "--setup", "large", "--hide-check",
                    "--runs", os.path.join(proj, "RUNS.md")], cwd=proj, capture_output=True, text=True, timeout=10800)
    new = sorted(set(os.listdir(runs_dir)) - before) if os.path.isdir(runs_dir) else []
    if not new:
        write({"round": rnd, "arm": arm, "error": "no eval record", "wall_s": round(time.time() - t0, 1)})
        return
    rec = json.load(open(os.path.join(runs_dir, new[-1])))
    for r in rec["results"]:
        write({"round": rnd, "arm": arm, "id": r["id"], "passed": r["passed"], "in_write": r["tokens_in"],
               "cache_read": r.get("cache_read", 0), "out": r["tokens_out"], "wall_s": round(r["wall_ms"] / 1000, 1),
               "eur_penelope": r["eur"], "run_id": rec["id"], "error": r.get("error", "")})


os.makedirs(os.path.join(BASE, "work"), exist_ok=True)
for rnd, order in enumerate(ORDERS, 1):
    for arm in order:
        print(time.strftime("%H:%M:%S"), "round", rnd, "arm", arm, flush=True)
        if arm == "claude":
            claude_arm(rnd)
        else:
            penelope_arm(rnd, arm)
print(time.strftime("%H:%M:%S"), "done", flush=True)
