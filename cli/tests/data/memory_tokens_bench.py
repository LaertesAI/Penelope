#!/usr/bin/env python3
"""Tokens per memory lookup, hit quality and latency, before and after the map (mapdb.rs).

    python3 memory_tokens_bench.py --old BIN_OLD --new BIN_NEW --dir /tmp/.../store --json result.json

The store is synthetic and realistic in size: 300 waypoints, 2,000 notes (60 of them known facts), 12 shared rules,
25 tool lessons (8 near duplicates) and 5 Kerkis cluster logs of 100 entries (12 known facts). 82 questions: 60 about
a note fact (20 each of kinds A, B, C), 12 about a log fact and 10 that nothing in the store answers.

  A  the words of the note ("which port does the caching service in java use")
  B  the attribute as a synonym ("what is the socket number of java caching")
  C  no domain ("caching port"): the topic exists in 15 domains

A hit means the answer value appears in the output. Tokens are characters / 4, rounded up (the estimate of
core/src/timing.rs). No model is called. The owner's memory is never read: HOME points into --dir.
"""
import argparse, json, os, random, shutil, statistics, subprocess, time

DOMAINS = ["rust", "python", "java", "web", "devops", "database", "security", "testing", "git", "docs", "ml", "mobile", "infra", "billing", "auth"]
TOPICS = ["errors", "caching", "logging", "retries", "timeouts", "migrations", "deployment", "monitoring", "queues", "sessions", "backups", "metrics",
          "config", "secrets", "builds", "linting", "tracing", "pagination", "uploads", "scheduling", "rollouts", "indexes", "limits", "alerts", "mocks",
          "fixtures", "profiles", "feature flags", "health checks", "rate limits"]
ADVICE = ["prefer small functions", "keep the interface narrow", "write the test first", "avoid global state", "log the request id", "fail fast on bad input",
          "pin the dependency version", "document the failure mode", "use the shared helper", "check the return value", "keep the config in one file",
          "review the diff before merging", "measure before tuning", "name the unit in the variable", "close the handle in the same scope",
          "keep one owner per module", "handle the empty case", "return early on error", "put a ceiling on every call", "cache only what is cheap to rebuild"]
THINGS = ["handler", "worker", "client", "adapter", "wrapper", "gateway", "loader", "runner", "parser", "scheduler", "validator", "exporter"]
PLACES = ["src/lib", "src/api", "ops/run", "docs/guide", "tests/unit", "config/prod", "scripts/ci", "app/core"]
ATTRS = [("port", "socket number", "The {t} service in {d} listens on port {v}.", lambda r: str(r.randrange(2000, 9999))),
         ("owner", "responsible person", "The owner of {t} in {d} is {v}.", lambda r: r.choice(["Maren", "Jonas", "Ilka", "Tobias", "Neele", "Piet", "Sanne", "Lorenz"]) + " " + r.choice(["Voss", "Kranz", "Hell", "Brandt", "Aaltonen", "Weiss"])),
         ("deadline", "due date", "The {t} migration deadline for {d} is {v}.", lambda r: "2026-%02d-%02d" % (r.randrange(1, 13), r.randrange(1, 28))),
         ("version", "release", "The {t} component of {d} runs version {v}.", lambda r: "v%d.%d.%d" % (r.randrange(1, 9), r.randrange(0, 20), r.randrange(0, 30))),
         ("limit", "quota", "The {t} limit in {d} is {v}.", lambda r: "%d requests per minute" % r.choice([120, 250, 480, 900, 1500])),
         ("region", "zone", "The {t} region of {d} is {v}.", lambda r: r.choice(["eu-north", "eu-west", "us-east", "ap-south"]) + "-%d" % r.randrange(1, 9)),
         ("timeout", "time limit", "The {t} timeout in {d} is {v}.", lambda r: "%d seconds" % r.choice([5, 15, 45, 90, 240])),
         ("contact", "reach", "The contact for {t} in {d} is {v}.", lambda r: "ops-%04x@example.org" % r.randrange(65535)),
         ("budget", "funding", "The {t} budget of {d} is {v}.", lambda r: "%d EUR" % (r.randrange(10, 99) * 100)),
         ("license", "terms", "The {t} license of {d} is {v}.", lambda r: r.choice(["Apache-2.0", "MIT", "MPL-2.0", "GPL-3.0"]) + " exception %d" % r.randrange(10, 99))]
LESSONS = ["Read the file before an edit.", "Run cargo test with --release in this folder.", "The build script lives in scripts/build.sh.", "Use grep with -n to get line numbers.",
           "Do not run the tests without the offline flag.", "The config file is config/prod.toml.", "A failed edit means the file changed; read it again.",
           "Check git status before a commit.", "The CI needs the lockfile to be committed.", "Write the path as an absolute path in the read tool.",
           "tree shows two levels by default; ask for more when needed.", "The server port is set in the env file.", "Quote paths that contain spaces.",
           "Long outputs are cut; use run_detail with a pattern.", "The linter runs before the tests.", "Prefer find over a shell loop.",
           "Never edit the generated files under target.", "The docs build needs the mdbook binary.", "Commit messages are short and in the imperative.",
           "Check that the branch is not main before a push."]
DUPES = ["Always read the file before you edit it.", "Run the cargo tests with the release flag in this folder.", "Read the file again after a failed edit.",
         "Check the git status before you commit.", "Quote any path that has spaces in it.", "Use grep -n to see line numbers.",
         "Do not edit generated files in target.", "The linter is run before the tests."]
RULES = ["Always answer in German unless asked otherwise.", "Never add emojis to code or commit messages.", "Prefer short sentences and plain words.",
         "Ask before deleting any file.", "Keep functions under 40 lines where possible.", "Use tabs in Makefiles and spaces elsewhere.",
         "Write tests for every bug fix.", "Do not push to main directly.", "Explain the reason for a change in the commit body.",
         "Use metric units and the 24 hour clock.", "Prefer the standard library over a new dependency.", "Never print secrets in logs."]
UNKNOWN = ["what is the airspeed of the quantum zeppelin", "who painted the ceiling of the sistine chapel", "how many moons does neptune have",
           "recipe for sourdough starter hydration", "what is the capital of kazakhstan", "when was the treaty of westphalia signed",
           "boiling point of liquid nitrogen", "lyrics of the national anthem of brazil", "weather in lisbon next week", "who won the 1998 world cup"]
VAL_TOKEN = {}


def build(base, seed=11):
    rng = random.Random(seed)
    shutil.rmtree(base, ignore_errors=True)
    root, shared, home = [os.path.join(base, x) for x in (".penelope", "global", "home")]
    mem = os.path.join(root, "memory")
    for d in (os.path.join(mem, "notes"), os.path.join(shared, "notes"), os.path.join(root, "clusters"), home):
        os.makedirs(d)
    json.dump({"global_memory": shared}, open(os.path.join(root, "config.json"), "w"))
    wps = []
    for d in DOMAINS:
        for t in rng.sample(TOPICS, 20):
            wps.append((d, t))
    notes = {w: [] for w in wps}
    facts = []
    picks = rng.sample(wps, 60)
    for i, (d, t) in enumerate(picks):
        attr, syn, tmpl, gen = ATTRS[i % len(ATTRS)]
        val = gen(rng)
        notes[(d, t)].append(tmpl.format(t=t, d=d, v=val))
        facts.append({"d": d, "t": t, "attr": attr, "syn": syn, "val": val, "kind": "ABC"[i % 3]})
    n_noise = 2000 - 60
    for j in range(n_noise):
        d, t = rng.choice(wps)
        a, b = rng.sample(ADVICE, 2)
        shape = rng.randrange(4)
        if shape == 0:
            s = "For %s in %s, %s and %s." % (t, d, a, b)
        elif shape == 1:
            s = "The %s %s of %s lives in %s." % (t, rng.choice(THINGS), d, rng.choice(PLACES))
        elif shape == 2:
            s = "When the %s fails in %s, %s before you retry." % (t, d, a)
        else:
            s = "Do not mix %s with %s in %s code; %s." % (t, rng.choice(TOPICS), d, b)
        if s not in notes[(d, t)]:
            notes[(d, t)].append(s)
    ids = {}
    for (d, t), lines in notes.items():
        wid = "%s/%s" % (d, t.replace(" ", "-"))
        ids[wid] = lines
    tools = {"tools/" + n: [] for n in ("edit", "run", "read", "project", "git")}
    for i, l in enumerate(LESSONS):
        tools[list(tools)[i % 5]].append(l)
    for i, l in enumerate(DUPES):
        tools[list(tools)[i % 5]].append(l)
    ids.update(tools)
    mp = {"": {"title": "start", "signs": [], "children": []}}
    for wid, lines in ids.items():
        parts = wid.split("/")
        for k in range(1, len(parts) + 1):
            cid = "/".join(parts[:k])
            if cid not in mp:
                mp[cid] = {"title": parts[k - 1], "signs": [], "children": []}
                parent = "/".join(parts[:k - 1])
                mp[parent]["children"].append(cid)
        signs = []
        for l in lines:
            for w in l.lower().replace(".", "").replace(",", "").split():
                if len(w) > 1 and w not in signs and len(signs) < 40:
                    signs.append(w)
        mp[wid]["signs"] = signs
        with open(os.path.join(mem, "notes", wid.replace("/", "__") + ".md"), "w") as f:
            f.write("# %s\n\n" % wid + "".join("- %s\n" % l for l in lines))
    json.dump(mp, open(os.path.join(mem, "map.json"), "w"), indent=2)
    json.dump({"": {"title": "start", "signs": [], "children": ["rules"]}, "rules": {"title": "rules", "signs": [], "children": []}},
              open(os.path.join(shared, "map.json"), "w"))
    with open(os.path.join(shared, "notes", "rules.md"), "w") as f:
        f.write("# rules\n\n" + "".join("- %s\n" % r for r in RULES))
    # cluster logs: 5 x 100 entries; 12 facts
    logs = []
    slots = rng.sample(range(500), 12)
    logfacts = []
    for i, s in enumerate(slots):
        attr, syn, _, gen = ATTRS[i % len(ATTRS)]
        ent = "svc-%s-%d" % (rng.choice(["atlas", "borealis", "cinder", "dune", "ember", "fjord"]), i)
        val = gen(rng)
        logs.append((s, ent, attr, val))
        logfacts.append({"ent": ent, "attr": attr, "syn": syn, "val": val})
    byslot = {s: (e, a, v) for s, e, a, v in logs}
    t0 = int(time.time()) - 5000
    for c in range(5):
        cid = "c%d-1700000%05d" % (c + 1, c)
        os.makedirs(os.path.join(root, "clusters", cid))
        with open(os.path.join(root, "clusters", cid, "memory.log"), "w") as f:
            for k in range(100):
                s = c * 100 + k
                if s in byslot:
                    ent, attr, val = byslot[s]
                else:
                    ent, attr, val = "task-%d" % s, rng.choice(ATTRS)[0], rng.choice(ADVICE)
                text = "\n## memory · %s\nENT: %s\nATT: %s\nVAL: %s\nSRC: mcp\nREF: docs/x.md\n" % (ent, ent, attr, val)
                f.write(json.dumps({"t": t0 + s, "C": cid, "L": 1, "text": text}) + "\n")
    # questions
    qs = []
    for f in facts:
        k = f["kind"]
        if k == "A":
            q = "what %s does the %s service in %s use" % (f["attr"], f["t"], f["d"]) if f["attr"] == "port" else "what is the %s of %s in %s" % (f["attr"], f["t"], f["d"])
        elif k == "B":
            q = "what is the %s of %s %s" % (f["syn"], f["d"], f["t"])
        else:
            q = "%s %s" % (f["t"], f["attr"])
        qs.append({"q": q, "answer": f["val"], "kind": k})
    for f in logfacts:
        qs.append({"q": "what is the %s of %s" % (f["attr"], f["ent"]), "answer": f["val"], "kind": "L"})
    for u in UNKNOWN:
        qs.append({"q": u, "answer": None, "kind": "U"})
    return root, home, qs


class Mcp:
    """A Kerkis memory server over stdio; one process for all calls, as an agent runs it."""
    def __init__(self, bin_, root, home, flags=()):
        env = dict(os.environ, HOME=home)
        self.p = subprocess.Popen([bin_, "--root", root, "mcp", "serve", "kerkis"] + list(flags), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, env=env)
        self.id = 0
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}})

    def rpc(self, method, params):
        self.id += 1
        t = time.perf_counter()
        self.p.stdin.write((json.dumps({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}) + "\n").encode())
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        return json.loads(line) if line else {}, (time.perf_counter() - t) * 1000

    def call(self, name, args):
        r, ms = self.rpc("tools/call", {"name": name, "arguments": args})
        try:
            return r["result"]["content"][0]["text"], ms
        except (KeyError, IndexError):
            return json.dumps(r), ms

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=5)


def toks(text):
    return -(-len(text) // 4)


def run(bin_, root, home, args):
    env = dict(os.environ, HOME=home)
    t = time.perf_counter()
    p = subprocess.run([bin_, "--root", root] + args, capture_output=True, env=env, timeout=120)
    ms = (time.perf_counter() - t) * 1000
    return p.stdout.decode("utf-8", "replace"), ms


def hit(out, ans):
    return ans is not None and ans.lower() in out.lower()


def summarize(rows):
    ans = [r for r in rows if r["answer"] is not None]
    unk = [r for r in rows if r["answer"] is None]
    out = {"tokens_mean": round(statistics.mean(r["tok"] for r in rows), 1), "tokens_p95": sorted(r["tok"] for r in rows)[int(0.95 * (len(rows) - 1))],
           "hit": round(sum(r["hit"] for r in ans) / len(ans), 3), "latency_p50_ms": round(statistics.median(r["ms"] for r in rows), 1),
           "latency_p95_ms": round(sorted(r["ms"] for r in rows)[int(0.95 * (len(rows) - 1))], 1)}
    out["false_hits_on_unknown"] = sum(1 for r in unk if r["nonempty"]) if unk else None
    for k in "ABCL":
        sub = [r for r in ans if r["kind"] == k]
        if not sub:
            continue
        out["hit_" + k] = round(sum(r["hit"] for r in sub) / len(sub), 3)
        out["tok_" + k] = round(statistics.mean(r["tok"] for r in sub), 1)
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--old", required=True)
    ap.add_argument("--new", required=True)
    ap.add_argument("--dir", required=True)
    ap.add_argument("--json")
    a = ap.parse_args()
    root, home, qs = build(a.dir)
    res = {"questions": len(qs)}
    # --- the old tools
    old_go, old_find, old_flow = [], [], []
    for q in qs:
        o, ms = run(a.old, root, home, ["memory", "go", q["q"]])
        go = {"tok": toks(o), "ms": ms, "hit": hit(o, q["answer"]), **{k: q[k] for k in ("answer", "kind")}, "nonempty": "no waypoint" not in o and "no notes" not in o}
        old_go.append(go)
        o2, ms2 = run(a.old, root, home, ["memory", "find", q["q"]])
        fi = {"tok": toks(o2), "ms": ms2, "hit": hit(o2, q["answer"]), **{k: q[k] for k in ("answer", "kind")}, "nonempty": not o2.startswith("unknown")}
        old_find.append(fi)
        # the flow a model follows: find, and when the line does not hold the answer, read the first waypoint it points at
        tk, mst, h = fi["tok"], ms2, fi["hit"]
        if not h and fi["nonempty"]:
            import re
            m = re.search(r'read: memory_go "([^"]+)"', o2)
            if m:
                o3, ms3 = run(a.old, root, home, ["memory", "go", m.group(1)])
                tk += toks(o3); mst += ms3; h = hit(o3, q["answer"])
        old_flow.append({"tok": tk, "ms": mst, "hit": h, **{k: q[k] for k in ("answer", "kind")}, "nonempty": fi["nonempty"]})
    res["old_go"], res["old_find"], res["old_flow"] = summarize(old_go), summarize(old_find), summarize(old_flow)
    # --- the new tool, first call builds the map
    first_o, first_ms = run(a.new, root, home, ["memory", "lookup", qs[0]["q"]])
    res["new_first_call_ms"] = round(first_ms, 1)
    for budget in (80, 160, 320):
        rows = []
        for q in qs:
            o, ms = run(a.new, root, home, ["memory", "lookup", "--budget", str(budget), q["q"]])
            h = hit(o, q["answer"])
            tk = toks(o)
            if not h and q["answer"] is not None and budget == 160 and o.strip() != "unknown":
                import re
                m = re.search(r"^(\S+): (\d+)", o, re.M)
                if m:
                    label, n = m.group(1), m.group(2)
                    handle = ("%s:%s" % (label, n)) if label.startswith("c:") else "%s#%s" % (label, n)
                    o2, ms2 = run(a.new, root, home, ["memory", "open", handle])
                    tk += toks(o2); ms += ms2; h = hit(o2, q["answer"])
            rows.append({"tok": tk, "ms": ms, "hit": h, **{k: q[k] for k in ("answer", "kind")}, "nonempty": o.strip() != "unknown"})
        res["new_lookup_%d" % budget] = summarize(rows)
    # --- the Kerkis server, questions about log entries: JSON pointers and memory_get (before) against compact (after)
    logq = [q for q in qs if q["kind"] == "L"]
    srv = Mcp(a.old, root, home)
    rows = []
    for q in logq:
        o, ms = srv.call("memory_find", {"query": q["q"]})
        tk, h = toks(o), hit(o, q["answer"])
        if not h:
            try:
                ptrs = json.loads(o)["pointers"]
            except (ValueError, KeyError):
                ptrs = []
            for ptr in ptrs[:3]:
                if ptr["read"].startswith("memory_get"):
                    g, ms2 = srv.call("memory_get", {"id": ptr["id"]})
                    tk += toks(g); ms += ms2
                    if hit(g, q["answer"]):
                        h = True
                        break
        rows.append({"tok": tk, "ms": ms, "hit": h, "answer": q["answer"], "kind": "L", "nonempty": True})
    srv.close()
    res["kerkis_find_get_old"] = summarize(rows)
    srv = Mcp(a.new, root, home)
    rows = []
    for q in logq:
        o, ms = srv.call("memory_find", {"query": q["q"], "compact": True})
        rows.append({"tok": toks(o), "ms": ms, "hit": hit(o, q["answer"]), "answer": q["answer"], "kind": "L", "nonempty": True})
    srv.close()
    res["kerkis_find_compact_new"] = summarize(rows)
    # --- prompt block per request
    reqs = [q["q"] for q in qs[:60:6]]
    for name, extra in (("old", ["--old"]), ("new", [])):
        b = a.new
        ts = []
        for r in reqs:
            o, ms = run(b, root, home, ["memory", "block"] + extra + [r])
            ts.append(toks(o))
        res["block_" + name] = {"tokens_mean": round(statistics.mean(ts), 1), "tokens_max": max(ts)}
    # --- the empty-request block (what every turn carries)
    for name, extra in (("old", ["--old"]), ("new", [])):
        b = a.new
        o, _ = run(b, root, home, ["memory", "block"] + extra + ["zzzz nothing"])
        res["block_idle_" + name] = toks(o)
    # --- index size and rebuild
    o, ms = run(a.new, root, home, ["memory", "reindex"])
    res["reindex_ms"] = round(ms, 1)
    res["reindex_out"] = o.strip()
    sz = sum(os.path.getsize(os.path.join(root, "memory", f)) for f in os.listdir(os.path.join(root, "memory")) if f.startswith("index.db"))
    res["index_bytes"] = sz
    print(json.dumps(res, indent=1))
    if a.json:
        json.dump(res, open(a.json, "w"), indent=1)


if __name__ == "__main__":
    main()
