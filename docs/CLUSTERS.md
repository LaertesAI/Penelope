# Penelope as a cluster framework

## At a glance

Penelope does not start one model that calls other models. An **orchestrator** model splits a goal and creates 1 to 4 **clusters**. A cluster is a group of parts (workers, an optional validator) with one job, one shared `memory.md` and its own budget. The pieces, with where each one is described:

| Piece | What it is | Command | Details |
|---|---|---|---|
| Orchestrator | the model that plans, creates and kills clusters and reads their reports; a hanging cluster is killed and respawned with a prompt that names where it got stuck | `/cluster GOAL`, `penelope cluster run GOAL` | [Parts](#parts), [Lifecycle](#lifecycle) |
| Profile | the parts of a cluster: names, roles, models, validator, retries, depth; built-ins `coding`, `backend`, `frontend`, `live-test`, `research`, `solo` | `penelope cluster profiles` | [Cluster profile](#cluster-profile) |
| Cascade | a small model works first, a stronger model reruns only the parts that failed after the validator's final FAIL | profile field `escalate_model` | [Cascade](#cascade) |
| Factory | a profile with a schedule and one purpose, run by an operating-system timer, with an approval per run if the spec asks for it | `penelope factory new/list/install/run/stop/approve` | [Factories](#factories) |
| Workflow | a small script that steers several agents in fixed steps, run in a sandbox without network | `penelope workflow run` | [`WORKFLOWS.md`](WORKFLOWS.md) |
| App | a small HTML page with data from `.penelope/`, installed after a check of its scripts and a yes; built-in examples `token-budget` and `cluster-view` | `penelope app list/install/open/new` | [`MODS.md`](MODS.md), `apps/` |
| Mod | a folder with a manifest that changes the interface (theme, labels, hidden panels); it runs no code | `/mod on NAME`, `penelope mod list` | [`MODS.md`](MODS.md) |

Measured so far: a first test with 50 tasks where a Haiku cluster solved 39 and Sonnet alone 35 (p = 0.125, no proven lead), and SWE-bench 50 where the cascade solved 2 tasks fewer than Sonnet alone at 2.2 times the cost. See [`RESEARCH.md`](RESEARCH.md).

Written on 2026-11-25 from the user's description. Status: the first working layer is built in `cli/src/clusters.rs`
(profiles, parts, reports, one memory file, validator retry, dependencies, parallel execution and the cluster tools).
`PLAN.md` and `ROADMAP.md` still describe the older agent layer; the cluster layer is the target architecture for the
fixed role chain.

## What is built now

- A cluster profile is a JSON file under `.penelope/clusters/profiles/NAME.json`, or one of the built-ins `coding`,
  `backend`, `frontend`, `live-test`, `research` and `solo`.
- A profile is a list of parts. A part has `name`, `role`, `slot`, `task`, `model` and optional `mcp`. `model` may be
  `main`, `weak`, `scout`, `judge`, `worker`, a role name, or a full model setting (for example an OpenCode model).
- The orchestrator asks the router model for a plan of 1–4 clusters and falls back to one `coding` cluster. It can be
  forced with `--profile`.
- Clusters with no `after` start together in threads; a cluster waits for the ids named by `after`. A subcluster waits
  for its parent and its depth is checked against the parent's `max_depth`.
- Every part writes into the cluster's one `memory.md`. The validator reads that memory, runs the project's check where
  it can, and answers `PASS` or `FAIL`. A `FAIL` sends the result back to the workers for up to `retries` rounds.
- A profile with a worker part gets `worktree: true` by default: its cluster works in a branch `agent/<id>` under
  `.penelope/worktrees/`. The patch reaches the live tree only after the validator answered `PASS`; a conflict is
  reported and leaves the worktree for inspection. `kill` removes the worktree and its branch. `research` and
  `live-test` set `worktree: false` explicitly.
- The report file uses the compact line (`S:working|P:1/2|T:12s|F:backend|E:...|V:cargo test ok`). `V` is the check
  the validator ran and its result; `S:done` without a non-empty `V` is not accepted. `cluster_status` shows the tree,
  one cluster, its parts, report and memory.
- A part may set `quorum: 2`. It runs on its model and on the profile's `second_model` (default `weak`); if the two
  answers agree the part is done, otherwise the profile's `decider_model` (default `main`) is called once. The cluster
  state carries `quorum.agreed` and `quorum.escalated`; the report stream gets a `QUORUM` line.
- A profile may set `escalate_model` (a cascade, see [Cascade](#cascade)): after the validator's final FAIL, or a worker
  error, the failing parts run once more on that model with the feedback, then the validator answers again.
- A profile may set `shadow_of: MAIN`, or `penelope cluster run --shadow PROFILE` names a shadow. The shadow runs on
  the same task in its own worktree after the main clusters; its files are never merged. The match rate of outputs and
  checks is written into the main cluster state, the report stream and `.penelope/clusters/shadow.json`.
- `penelope cluster advise [NAME]` scores each part and task type. `--apply` writes the best recorded model setting into
  the profile for the next run; it refuses while a cluster with that profile is running, because a running cluster keeps
  the profile it started with.
- Tools: `cluster_start`, `cluster_status`, `cluster_kill`. Commands: `/cluster GOAL`, `/clusters`,
  `penelope cluster run/list/status/dump/profiles/kill`.
- A factory is a copy of a profile with a schedule (`every: "3h"` or `at: "09:30"`) and one purpose. The timer lives
  in the operating system (systemd user timer, launchd, Task Scheduler), so a factory runs while Penelope is closed.
  Commands: `/factory new/list/install/run/stop`, `penelope factory ...`; registry `.penelope/factories.json`.
- Live check: a `solo` cluster with the real Claude command created `hello.txt`, ran `cat`, and the haiku validator
  returned `PASS` with the `cat` evidence. The cluster closed `S:done|P:2/2|T:12s`.

## Orchestration between running parts (30.11.2026)

Six additions close gaps 1, 2, 5, 6, 7 and 9 of the harness comparison. Each has a tool, a `penelope cluster ...` command
and a `/cluster ...` command in the TUI. Everything below works without a model call of its own, except the Gegenprobe and
the compaction of a fork.

**Task cards and mailboxes** (`board.rs`, `orch.rs`). A whiteboard entry of kind `task` is a card with a state (`open`,
`claimed`, `done`, `failed`, `vetoed`), an optional addressee (`to`: `PART` or `CLUSTER/PART`) and `blocked_by` (card ids).
`board_send` writes a card, `board_claim ID` takes it, `board_claim ID state` ends, returns or (orchestrator only) vetoes it.
A claim runs under `board.lock`: of eight parts that claim at once, one wins. A card with open blockers, a card addressed
to another part and a card that is not `open` cannot be claimed; a blocker that left the board counts as done. An entry
with `to` reaches that part's mailbox: after its next tool call Penelope adds `[mailbox: ...]` to the result, once per
entry, marked as data. The orchestrator is the caller that is no part: it reads every card (`penelope cluster cards`),
sends one (`penelope cluster send ID PART TEXT`) and vetoes one (`penelope cluster veto CARD`). Roles worker and judge have
both tools. Cards work while `board.enabled` is false; that switch only turns off the index in the prompts. Cards live as
long as the board (72 hours by default, then consolidation drops open cards).

**Steer, resume, tail** (`clusters.rs`, `orch.rs`). `penelope cluster steer ID PART TEXT` (tool `cluster_steer`) writes
`steer-PART.txt` in the cluster folder; the part reads it at its next tool call as `[steer from the orchestrator ...]`, before
its mail. A cluster that does not run refuses a steer. `penelope cluster resume ID PART [TEXT]` (tool `cluster_resume`) runs a
finished, failed, stuck or killed part again with the history it stored in `history-PART.json` (same model only) plus the new
text; without a stored history, or for a Claude CLI part, it starts from the task and the earlier result as text. The cluster
state and the validator do not change. A cluster whose worktree is gone is refused. `penelope cluster tail ID PART [N]` (tool
`cluster_tail`, function `clusters::part_tail`) returns the last N tool calls of a part.

**Hook events** (`hooks.rs`). `part_done`, `part_failed`, `validator_fail`, `cluster_stuck`, `cluster_done` in `hooks` of
`config.json`. A hook gets the event as JSON on stdin; `match` names the part. Exit code 2 returns its text to the
orchestrator: `part_done` refuses the result (the part fails with `blocked by hook: TEXT`), `validator_fail` adds the text to the
workers' feedback, the others write it into `memory.md`, the report stream (`HOOK` line) and the summary line. Other codes and
timeouts let the cluster go on. `penelope cluster events ID` lists these lines.

**Structured results.** A worker part may carry `"schema": {...}` (type, enum, required, properties, items). Penelope checks the
answer in code before anything else reads it. An error costs one correction round with the error named; a second miss fails the
part with `schema_valid: false` and the validator model is not called. `status` prints `schema_valid` per part, the report
stream a `SCHEMA` line.

**Async and fork hand-off** (`modes.rs`). `hand_off` with `wait: false` checks and asks first, then returns a card id `hc-...`;
when the sub-session ends its result line lands in the inbox of the calling session (`penelope cluster handoffs` lists the
cards). `fork: true` passes the compacted history of the caller chat (the `compact.rs` summary of its stored history, or the plain
transcript when the chat has 4 turns or fewer) up to 12,000 characters, marked as data, instead of the 1,500 character context. A
chat without a stored history (claude command session, no finished turn yet) refuses a fork. The fork sees the history up to the
last finished turn.

**Gegenprobe** (`"adversary": {"name": "gegenprobe", "model": "weak"}` in the profile). For every part with role `worker` an
adversary part (role `judge` by default, never a writer) tries to break the result with its tools: edge cases, inputs that fail, a
failing test. Its first line is `BROKEN` or `HOLDS`; a `BROKEN` without a tool call is not evidence and is dropped. Verified
findings go to the worker for one fix round; the adversary does not look at the fix. The part shows `gegenprobe: holds | broken,
fixed | broken`; the findings are in `memory.md`. One adversary call per worker result plus at most one fix call.

**Budget-aware parallelism.** With `budget_eur` (or `session_budget_eur`) set, the width of a wave is
`floor(remaining / (cost per part * 1.25))`, at least 1 and never above `max_parallel` or the number of ready parts. The cost per
part is the observed average of the parts that finished in this round, else the estimate of the ready parts; with a budget and no
known price the first wave runs one part. A narrower wave writes a `PARALLEL n of max` line into the report stream.

## The idea in one paragraph

Penelope does not start one model that calls other models. Penelope is a cluster framework: an orchestrator model
gets the task, splits it, and creates clusters. A cluster is a group of model workers with one job (for example
"dev" or "search"), its own profile and its own budget. Clusters report to the orchestrator at a set interval.
The orchestrator sees a cluster that hangs, asks it for a compressed state, kills it, and respawns a new cluster
with a prompt that names where the old one got stuck. The models of Laertes are built for roles inside clusters:
Nostos calls tools, Tiresias routes, Argos judges, Aiolos compresses.

## Whiteboard

Parts of one project do not hand each other only a summary. Every part prompt carries the index of the whiteboard (a header and 12 lines, pinned first, then the newest) next to the notes of its neighbours, and a part opens the entries it needs with `board_read`. Decisions with their reasons, rejected options and open questions go there with `board_write`. After 72 hours the board is consolidated into the project memory. The entry format, the token budget, the life cycle and the measurement are in [WHITEBOARD.md](WHITEBOARD.md).

## Parts

| Part | What it does |
|---|---|
| Orchestrator | one model the user picks: the Laertes routing model, Claude Sonnet, or another. It holds the plan, creates and kills clusters, reads their reports |
| Cluster | a group of workers with one job, created from a cluster profile. It may create subclusters up to the depth limit |
| Cluster profile | the settings of one cluster, see below |
| Report | the short state a cluster sends to its parent at each interval |
| State dump | the compressed full state a cluster returns when its parent asks or kills it |
| Zombie watch | the check in the orchestrator that finds clusters which repeat themselves or make no progress |

## Cluster profile

| Field | Example | Meaning |
|---|---|---|
| `name` | `dev` | job of the cluster |
| `model` | `nostos-1-mini`, `claude-sonnet` | model of the workers |
| `workers` | 2 | number of parallel workers |
| `reasoning` | `off` | thinking on or off; a dev cluster that only applies a known change needs none |
| `output` | `format-only` | no comments and no free text, only the answer in the agreed format |
| `report_every` | `5m` | interval of the report to the parent, free to set per cluster (30 s for a short job, 5 min for a large one). Default `0`: no periodic report, so the watch counts only tool calls |
| `max_depth` | 2 | how many levels of subclusters this cluster may create below itself |
| `budget` | `tokens: 200000, minutes: 30` | limit; a cluster over budget stops and returns its state dump |
| `tools` | `read, edit, run` | tools the workers may call; tool calls go through the routing model |
| `stuck_after` | `3 reports` | reports in a row without progress, or equal tool calls in a row, before the orchestrator treats the cluster as stuck. Default 3 |
| `worktree` | `true` | own git worktree and branch; default true when the profile has a worker part |
| `quorum` | `2` | independent answers per worker part: 1 (default) or 2 |
| `second_model` | `weak` | model setting of the second quorum answer |
| `decider_model` | `main` | model setting that decides a disagreement once |
| `shadow_of` | `coding` | this profile runs beside `coding` on the same task; its files are never merged |
| `escalate_model` | `main` | cascade model: after the validator's final FAIL, or a worker error, the failing parts run once more on it. Empty (default) is off |

A profile is a file under `.penelope/clusters/NAME.json`, so the user can keep and reuse profiles.

### Quorum and shadow

`quorum: 2` is a vote inside one part. The part's normal run keeps its tools and its worktree; the second answer is a
text-only call to `second_model` with the same task. A disagreement adds exactly one `decider_model` call, which
returns the answer the part keeps. The cluster JSON holds `quorum: {"agreed": N, "escalated": N}`, `cluster_status`
prints it, and `reports.jsonl` gets one `QUORUM` line per voted part.

`shadow_of: MAIN` (or `--shadow PROFILE`) runs a second profile on the same task. A shadow with a worker or lead part
always gets its own worktree, even if its profile says `worktree: false`, and its patch is never applied to the live
tree. After the main run the two are compared: worker outputs in order, the final state, and the validator evidence.
The result is written to the main cluster JSON (`match_rate`), `status`, `reports.jsonl`, `<main>/shadow.txt` and the
project file `.penelope/clusters/shadow.json` (last 100 runs). A profile-declared shadow runs after the main clusters
of the same orchestration, not at the same instant.

### Cascade

A cascade lets a small model work first and calls a stronger model only for the parts that failed.
`escalate_model` takes `main`, `weak`, a role name or a full model object. The default, an empty string, is off. A bad
name or an object without `model` is refused when the profile is parsed. The key is a JSON profile field; a `.cluster`
file cannot carry a model.

What triggers it, once per cluster run:

1. The validator says FAIL after the last retry (`retries` rounds used). A PASS never escalates. A validator that gave no
   verdict (its model failed or ran no check) is not a FAIL and does not escalate.
2. A worker part errors out (a model call failed, a dependency did not finish). A kill by the person, a zombie stop and
   a budget stop never escalate.

What happens:

- The parts the feedback names run again on `escalate_model`, each with the validator's feedback in its task. A
  feedback that names no worker part escalates every worker part. A part that errored runs again with its error text.
  Parts that already hold a good result keep it and do not run again, except a part that needs a rerun part (directly
  or through others): it holds a result built on the old one and runs again on its own model. The feedback is the
  validator's whole answer (2,000 characters at most), wrapped in a block marked as data, not instructions. With a
  worktree the task says the first attempt's edits are already in the files, so an append is not applied twice.
- A part that already runs on the escalation model is not run a second time on it; if no part qualifies, nothing is
  escalated and the first result stands.
- The part runs without a quorum, and the validator answers once more on its own model.
- The second verdict is final. There is no third round.
- `budget_eur` and `max_steps` apply as in every round. A budget used up before the second round skips it; the call
  that crosses the budget during it is the last call.
- `single_model: true` skips the validator for a one-worker profile without retries. A cascade needs the verdict, so
  `escalate_model` turns that shortcut off.

Where it shows: the cluster JSON holds `escalation: {"escalated": true, "parts": [...], "model": "..."}`;
`penelope cluster status ID` prints `Escalated: yes · parts ... · model ...`; the closing report line carries
`F:end escalated N`, and the run summary ends with `escalated PARTS to MODEL`. `reports.jsonl` gets an `ESCALATE` line.
`scores.json` counts each round once, for the parts that ran in it: the first FAIL (or a worker error) against the small
model and the second verdict against the escalated model, so `penelope cluster advise` sees both. `penelope eval` adds
an `escalated` column and `escalated N of M tasks` to its output and to `docs/RUNS.md`.

Cost model: a task that passes costs the small price. A task that fails costs the small price plus one attempt of the
large model on the failing parts and one more validator call. With a small-model pass rate `p`, the cost per task is
`small + (1 - p) * (large attempt + one validator call)`. The cascade is cheaper than the large model alone while
`(1 - p)` times the large attempt stays below the saving on the passing tasks. The measured context: on 150 easy tasks
Sonnet alone solved 150 for 1.58 EUR and a Haiku cluster 149 for 1.37 EUR. The eval setup `cluster-cascade` (profile
`eval-small-cascade`: `eval-small` with the validator on and `escalate_model: "main"`) measures the harder case; no
real run of it is recorded yet.

### Routing by the score table

`validate()` writes accepted and rejected results per part and task type into `.penelope/clusters/scores.json`, and
also counts which model setting produced them. `penelope cluster advise NAME` prints the parts that fail often and,
when a model has at least 3 results and 60 % accepted, names the best recorded model. `--apply` writes that setting
into `.penelope/clusters/profiles/NAME.json` (or the profile named by a cluster id) for the next run. It refuses a
profile that a queued or running cluster is using: a running cluster keeps the profile it started with.

### Factories

A factory is a profile with a schedule and one purpose. `/factory new NAME --profile P --every 3h` (or
`--at 09:30`) copies P into `.penelope/clusters/profiles/NAME.json`, adds `every`/`at` and `purpose`, and writes an
entry into `.penelope/factories.json`. `/factory install NAME --yes` renders and enables the operating-system timer:
a systemd user service and timer on Linux, a launchd plist on macOS, a Task Scheduler task on Windows. Every timer runs
`penelope cluster run --profile NAME GOAL`, the normal cluster command without the interface. `--dry` prints the units
and writes nothing; `/factory stop NAME` disables the timer and removes its unit files but keeps the profile. The run
count and the last result are in the registry; the cluster state stays under `.penelope/clusters/`.

Besides `--every` and `--at` a factory takes `--cron "MIN HOUR DOM MON DOW"`; the three are exclusive. The model tool
`factory_new` takes `cron` as well, and the clarify question for the schedule accepts a typed `cron 0 9 * * 1-5`.
The fields are `*`, numbers, lists `1,3`, ranges `1-5` and steps `*/15` or `1-10/3`; month names `jan` to `dec` and day
names `mon` to `sun` work (0 and 7 are Sunday). Penelope stores the schedule with numbers (`0 9 * * mon-fri` becomes
`0 9 * * 1-5`) in the registry, in the profile (`cron`) and in `penelope factory list`, which adds the words:
`cron 0 9 * * 1-5 (Mon to Fri at 09:00)`. `rows_json` carries `cron` next to `every` and `at`.

| Timer | What Penelope writes | Refused |
|---|---|---|
| systemd | `OnCalendar=Mon..Fri *-*-* 09:00:00`; a step becomes `START/STEP` (`*/15` is `00/15`), because systemd does not read `*/15` | |
| launchd | `StartCalendarInterval`: an array with one dict per hour, minute, day and month that the schedule names | a schedule that fires more than once an hour (`*/15 * * * *`, `0,30 * * * *`), or more than 200 entries; use `--every 15m` |
| Task Scheduler | one `CalendarTrigger` per time of day: `ScheduleByDay`, `ScheduleByWeek` for days of the week, `ScheduleByMonth` for days of the month and months | more than 24 times a day, or days of the week together with a month list |

Two more schedules are refused on every system: a day of month together with a day of week (cron runs on either, the
timers only on both) and a date that no month has (`31 feb`). The refusal comes when the factory is created, with the
reason, before anything is written. A factory run reports to the inbox (`factory_done`, `factory_failed`; see
[`INBOX.md`](INBOX.md)); while it runs, `.penelope/factories/NAME/running.json` holds its process id for the run cards.

## Lifecycle

1. The orchestrator gets the task and writes a plan: which clusters, which profiles, which order.
2. It creates the clusters (`cluster_create PROFILE TASK`). A cluster may create subclusters while its depth
   allows it.
3. Every cluster sends a report at its interval: `working`, `done`, `blocked`, with the step it is on and a progress
   counter.
4. The zombie watch compares the reports. A cluster is a zombie after `stuck_after` reports in a row without progress,
   or when a part repeats the same tool call with the same arguments and the same result `stuck_after` times in a row.
   Progress is a finished part, a new step, or a tool call that brought something new. While a tool call runs, or while
   a part waits for a free place, no report is counted. A model answer that takes longer than
   `stuck_after` times `report_every` still ends the cluster, because a hung connection looks the same.
   A part that waits for a job uses `job_read`, or a `run` command with a pause such as `sleep 30; tail build.log`.
   Three equal `read` calls on a log that does not grow are a loop.
5. For a zombie the orchestrator asks for the state dump (`cluster_dump ID`), reads it, and kills the cluster
   (`cluster_kill ID`). Killing a cluster kills its subclusters.
6. The orchestrator respawns with a new prompt: the old task plus the cause from the dump ("hung at the TLS
   handshake in src/net/handshake.rs:88, the proxy strips SNI; check that first"). It never respawns with the old
   prompt unchanged.
7. `done` reports flow up to the orchestrator, which merges the results and closes the plan.

## Report and state dump format

Clusters write for machines. No greeting, no full sentences, no paragraphs. One line, fields in a fixed order,
`KEY:value` pairs joined by `|`, values without spaces:

```
S:stuck|P:4/9|T:312s|F:src/net/handshake.rs:88|E:TLSHandshakeTimeoutAfter3Retries|TRIED:Timeout10s+PinRustls0.23|SUSPECT:ProxyStripsSNI
```

| Key | Content |
|---|---|
| `S` | state: working, done, blocked, stuck |
| `P` | progress: steps done / steps planned |
| `T` | time on the current step |
| `F` | file and line, or the resource it works on |
| `E` | the error or the open question |
| `TRIED` | what it tried, joined with `+` |
| `SUSPECT` | its guess of the cause |
| `OUT` | result or diff summary when done |
| `V` | the check the validator ran and its result; required when `S` is `done` |

Measured on 2026-11-25 with the Qwen2.5 tokenizer, tokens before and after removing spaces, tabs, commas and line
breaks:

| Text | Tokens | Without | Saved |
|---|---|---|---|
| one status line, 191 characters | 60 | 55 | 8 % |
| `memory.rs`, Rust, 21 KB | 5,575 | 4,685 | 16.0 % |
| `train.py`, Python, 7.5 KB | 2,178 | 1,754 | 19.5 % |
| error report, Markdown with code, 11 KB | 3,615 | 3,094 | 14.4 % |
| `PLAN.md`, prose, 13 KB | 3,361 | 3,277 | 2.5 % |

Code and diffs lose their indentation, so a state dump with code saves 15 to 20 percent. In prose the space
belongs to the word token (" word"), so removing it saves almost nothing; there the saving comes from leaving out
words. The format therefore fixes the fields, forbids prose and strips whitespace from code parts. The Aiolos
family (compression) is the place to train a denser code later.

## Tools of the orchestrator

| Tool | Arguments |
|---|---|
| `cluster_create` | profile, task, parent (optional) |
| `cluster_status` | id (empty: all clusters as a tree) |
| `cluster_dump` | id |
| `cluster_kill` | id, reason |
| `cluster_respawn` | id, extra prompt |
| `cluster_profile` | name, fields (create or change a profile) |

The routing model Nostos learns these six tools as part of the Penelope tool set, including the decision to kill:
a report with `S:stuck` or an unchanged `P` over `stuck_after` reports leads to `cluster_dump` and then
`cluster_kill`, not to waiting.

## Open points

- A cluster cannot yet create a new subcluster while it runs; the orchestrator writes subclusters into the plan.
- Workers inside one cluster run in order. Parallel workers need a merge rule for overlapping files.
- Cost is recorded per cluster and role, but there is no hard per-cluster stop while a model call is running.
- The calls of a Claude part are checked for a loop only after its command ended.
- The 8 Laertes families are parts with `slot` labels; a family in training blocks its cluster instead of being
  silently replaced. A real plan endpoint is still missing.
- A quorum's second answer is text-only: it has no tools, so it compares the part's answer, not a second patch. The
  decider replaces the answer text but cannot undo file changes the first answer already made.
- A shadow runs after the main clusters of the same orchestration, not at the same instant. An explicit `--shadow`
  attaches to the first top-level cluster; profile-declared shadows run for every top-level profile they name.
- `advise --apply` needs at least one model with 3 results and 60 % accepted before it prefers that model; without such
  a row it switches to the other setting (`main`/`weak`). It does not edit `.cluster` files, which cannot carry a model.
