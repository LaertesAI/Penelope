# Cost mode with automatic escalation

Config `route` has two values. `fixed` is the default: the main role runs on the `main` model, as before. `auto` starts
every task on the weak model with effort low and moves it to the main model with effort high when a trigger fires.

## Turn it on

- In the interface: `/route auto`. `/route fixed` turns it off. `/route` shows the mode, the current model, the effort
  and the number of escalations in this session.
- In `.penelope/config.json`: `"route": "auto"`. `"route_context_limit": 100000` sets the context trigger.
- The weak model is the `weak` setting (default `claude-cli` `haiku`), the main model is the `main` setting (default
  `sonnet`). Both must use the same kind, provider and base URL. With different hosts the mode stays inactive and
  `/route` says so, so an escalation never sends the weak history to another host.
- The test trigger needs `test_command` in the config. Without it Penelope does not run tests, so no test result exists.

The footer shows `auto · haiku low`, and after an escalation `auto · sonnet high (escalated: tests failed 2x)`.

## What a task is

A task is one chat: a new session, `/new` or one eval task. A task starts on the weak model. After an escalation it
stays on the main model until the next task starts. `/escalate` before the first turn applies to the coming task and is
counted once. Two chats on one folder keep separate state.

## Triggers

Each is counted per task.

1. The test command fails twice in a row. The first failure raises the weak effort from low to medium. A pass between
   two failures resets the count.
2. Eurykleia reports `E_STRIKES`: 3 failed calls of one tool in one turn.
3. You type `/escalate`, or a message that is only "nochmal", "retry" or "try again".
4. The context of the last turn is over `route_context_limit` tokens (default 100,000, the point where the Haiku 5.5
   price rises).

A change applies from the next turn. If a trigger fires inside a weak turn (tests or strikes), Penelope runs one
follow-up turn on the main model in the same call, so a one-shot run such as an eval task also escalates. A weak turn
is not cut short: it ends on its own, or on the third failed test run (`test_attempts`).

## What is recorded

`.penelope/usage.json` holds `route.tasks`, `route.escalated`, `route.reasons` (a count per reason) and `route.log`
(the last 500 tasks with `escalated` and `reason`). `penelope eval` prints `escalation rate: N of M tasks` per setup
when tasks ran in `auto`.

## Measured basis

Measured on 27.11.2026 on 28 hard SWE-bench tasks with the same harness:

| setup | solved | cost (computed) | wall time |
|---|---|---|---|
| Sonnet 5.5 | 8 of 28 | 1.5065 EUR | 2,125 s |
| Haiku 5.5, effort low | the same 8 of 28 | 0.1446 EUR (9.6 %) | 1,619 s |

- Effort low cut output tokens by 58.6 % without losing a hit.
- Prices from the official Anthropic page, per million tokens up to 100k prompt tokens: Haiku 5.5 0.10 / 0.50 USD,
  Sonnet 5.5 2.00 / 10.00 USD. The EUR figures are computed from these prices, not billed.
- Claude Code with Haiku low solved 9 of 28. No Penelope-specific gain over another harness is shown. The saving comes
  from the model and the effort level.

Caveats:

- The 28 tasks were also used for tuning. The result may not hold on other tasks.
- The 20-task hold-out for Haiku is still running.
- Both models solved the same 8 tasks. That says nothing about how often Haiku fails where Sonnet would succeed.

## Not measured yet

- The hold-out result.
- The escalation rate of `auto` on real tasks, and the cost and hit rate of the full mode against `fixed`.
- A real multi-model cluster (this mode switches one lead between two models; it does not run a cluster).
- The context trigger: the 100,000 limit comes from the price table, no run has hit it.

## Which workers do the work: `triangle.worker_mode`

| Value | Telemach (writes code) | Nostos (reads, runs tools) |
|---|---|---|
| `ask` (default) | local when it answers, else a model of a provider | the same |
| `local_both` | local | local |
| `nostos_only` | a model of a provider | local |
| `cloud_provider` | a model of a provider | a model of a provider |

`triangle_build`, `telemach_code` and the router read the same value. A local worker counts as present when its port
answers (Telemach 11436, Nostos 11435) or the endpoint set in `triangle.slots`.

With `local_both` or `nostos_only` a worker you wanted on this PC may not answer. Penelope then takes a model of a provider,
and never silently: one line goes to `.penelope/triangle/fallback.log` (time, mode, role, model), and the report of the build
or the reason of the route holds the same text. Test: `local_both_uses_the_local_workers_and_logs_every_fallback`.

## Limits

- Test results and strikes reach the chat as small signed files in Penelope's state folder (`PENELOPE_STATE_DIR`, default
  `~/.penelope/state`), one folder per chat, outside the workspace. The chat takes each file by
  renaming it. A file with a wrong signature is ignored, and `write` and `edit` refuse that folder. A command run
  through `run` is not blocked from writing there; the signature key is the only guard against that.
- The context size of a turn is its fullest single step: input, cache creation and cache read tokens. For an API turn
  it is the largest input of one request.

## Who does a step: `penelope route explain "TASK"`

One function (`core/src/delegate.rs`) picks the main turn, a scout, web scouts, workers, a workflow, a cluster or deep
research. It reads: read or write, number of files, independent parts, expected answer size, web, risk, context already
loaded, budget left, and the success of the weak model per kind of task (`stats.json`, `scout.kinds`: read, web, run).
Each rule returns its reason, and the command prints inputs, result, reason and the failure path. When no rule finds a
clear gain, the main turn does it: one strong model matched the cluster in most tests, and a subagent pays only when it
reads much and returns little. A failed subagent result (refusal, stub, failed check) goes up exactly one level, to the
main turn, with the digest of what was read, once (`Ladder`). The brief of a subagent is built by code: goal, area,
what is known, answer format, byte limit, check.

## Plans

The tool `plan` takes `steps` (id, phase, goal, files, needs, check, size S/M/L, exec main/scout/worker/person) once,
stores them in `.penelope/plan-steps.json` and answers with waves, the critical path and what to repair: a cycle, an
unknown id, a missing check, two parallel steps on one file, a step of size L, more than 5 files, several verbs, or a
step smaller than a tool call. Later calls send `set` (id and state) and get the ready steps back; `show` lists the open
ones. The compaction adds one line that points to the file. `items` (the flat list) still works.
