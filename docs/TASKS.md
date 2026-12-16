# Task board, session search, agent files, resume

Four features that keep work and knowledge across sessions. Code: `core/src/tasks.rs`, `core/src/sessindex.rs`,
`core/src/agentfiles.rs`.

## Task board

One JSON file per card in `.penelope/tasks/` (`t1.json`, `t2.json`, ...).

| Field | Meaning |
|---|---|
| `title`, `body` | what to do; the run reads only these |
| `state` | `ready`, `running`, `blocked`, `done`, `failed` |
| `depends_on` | ids of cards that must be `done` first |
| `attempts` | runs started so far |
| `heartbeat` | seconds since 1970 of the last sign of life of the runner, 0 when nothing runs |
| `last_error` | the reason of the last failure |
| `run`, `profile` | `turn` (a normal Penelope turn) or `cluster` with that profile |
| `step`, `cluster`, `result` | the last thing the run did, the cluster it started, the end result |

One pass of the dispatcher (`penelope task tick`):

1. A running card whose heartbeat is older than `tasks.stale_secs`, or whose runner process is gone, goes back to
   `ready`. The cause is appended to its body (`[recovered ...: no heartbeat for 300 s ...]`). A card that already used
   all its attempts becomes `blocked`.
2. Cards that are `ready` or `failed` and whose dependencies are all `done` start, up to `tasks.max_in_progress` at the
   same time. A start counts as an attempt.
3. A running card gets a heartbeat every `tasks.heartbeat_secs`. A `turn` card runs `penelope ask --json`, a `cluster`
   card runs `penelope cluster run --profile P`, both as a child process with the log in `.penelope/tasks/logs/ID.log`.
4. A run that ends well makes the card `done` (inbox: `task_done`). A run that fails makes it `failed`; the next tick
   runs it again. After `tasks.retries` retries (2) it is `blocked` (inbox: `task_blocked`). A card that the model
   closed with `task_done` during its run keeps that state.

The second attempt gets the error of the first and its last stored step in the prompt. Title, body and results are
masked like tool output (`tools::guard`) when they go into a prompt. A card that `task_add` or `task_done` wrote in a
session that had read outside text carries `tainted` (the source), and the prompt of that card and of the cards that
read its result says so. `task_add` and `task_done` are delegate calls: after outside text the person is asked first.
A `cluster` card finds its cluster by the task text (`Task card ID:`) while it runs and stores the id at once.

Settings (`tasks` in the settings): `max_in_progress` 1, `retries` 2, `stale_secs` 120, `heartbeat_secs` 10,
`timeout_secs` 3600, `cluster_stale_secs` 900.

### The timer

No daemon. `penelope task timer --every 1m` shows the unit, `--yes` installs it into the timer of the system (systemd
user timer, launchd agent or Task Scheduler task). It is a factory entry named `tasks-tick` without a profile whose
runner is `penelope task tick`; `penelope factory stop tasks-tick` removes it.

### Commands

```
penelope task add TITLE [--body TEXT] [--after t1,t2] [--cluster PROFILE]
penelope task list [--json]
penelope task show ID
penelope task run ID [--force]
penelope task tick
penelope task block ID [WHY]
penelope task retry ID
penelope task done ID [RESULT]
penelope task graph [--json]
penelope task resume [--list]
penelope task timer [--every 1m] [--yes]
```

Tools for the model: `task_add` (title, body, depends_on, profile), `task_list` (state), `task_done` (id, result). A
`task_add` from a session that read outside text asks the person first, like `session_message`. The `subagents` group of
the permissions switches `task_add` off.

### Plan graph

`tasks::graph_json(ctx)` returns `{"nodes": [...], "edges": [{"from": dependency, "to": card}], "counts": {...}}`.
A node has `id`, `title`, `state`, `run`, `attempts`, `heartbeat`, `last_error`, `depends_on`, `blocked_by` (the
dependencies that are not done), `level` (0 without dependencies) and `cycle` (a cycle made by hand-editing; such
cards never start). `penelope task graph` prints it as indented text, `--json` as the same JSON.

## Resume after a crash

`penelope task resume` finds what was running when the process ended:

- cards in `running` whose runner is gone or whose heartbeat is stale;
- clusters in `queued`, `working` or `validating` that nobody updated for `tasks.cluster_stale_secs`, except clusters
  that a card started and clusters that are the part of another cluster.

Each card goes back to `ready` and runs again at once with its last stored step in the prompt. Each cluster gets a
`dump.json` with the cause and is started again with `clusters::respawn` (at most twice per cluster), with the list of
the parts that had finished and the start of their results. `--list` only lists. The desktop calls
`tasks::orphans_json(ctx)` and `tasks::resume(ctx)`.

Limit: a cluster has no process id, so its last update is the only sign of life. A cluster whose parts run longer than
`cluster_stale_secs` without a change looks orphaned. The restart begins the cluster again with the finished parts named
in the prompt; it does not skip those parts inside the cluster runner.

## Session search

`.penelope/session-index.json` holds an inverted index over the stored conversations: for each word the sessions with
the count, for each session the length and the stamp of its transcript. Only items of kind `user` and `reply` are
indexed, so tool calls and tool results are not. `sessions::save_transcript` updates the one session after each
recorded turn; a search compares the transcript stamps first and indexes what changed, so the index heals itself.
Ranking is the BM25 of `toolsearch.rs`. A session needs at least half of the query words.

```
penelope sessions search WORDS
```

`memory_find` appends the sessions after the notes as pointers with the id `s:SESSIONID`, level 3 and the matching
line. The text of a session is level 3 like the notes of the person: the Kerkis MCP server (`penelope mcp serve
kerkis`) lists no session unless it was started with `--allow-person`.

## Agent files of other harnesses

```
penelope agents import --list
penelope agents import --from claude,codex,gemini
```

Reads `.claude/agents/*.md`, `.codex/agents/*.toml` and `.gemini/agents/*.md` of the project and the home folder (a
project file hides a home file of the same name) and writes one cluster profile with one part per file, named
`claude-NAME`, `codex-NAME`, `gemini-NAME`. Nothing in the files is executed.

| From the file | In the profile |
|---|---|
| prompt text, `description` | the task of the part |
| `model`: `opus`, `sonnet`, `inherit`, empty | `main` |
| `model`: `haiku` (or a name with `mini`, `flash`, `lite`, `nano`) | `weak` |
| any other model name | `main`, listed as not mapped |
| `tools`: Read, Write, Edit, Bash, Grep, Glob, WebFetch, WebSearch and the Gemini names | role `worker` when a tool writes or runs a command, else `scout` |
| Codex `sandbox_mode = "read-only"` | role `scout` |
| `maxTurns`, `max_turns` | `max_steps` (1 to 30, default 12) |

Every other field (`hooks`, `mcpServers`, `skills`, `color`, tables of a Codex file) and every tool without a
Penelope counterpart is listed as not mapped. A profile of the same name that was not imported from the same file stays
as it is.
