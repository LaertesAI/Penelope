# Permissions

One field per group of tools, each `allow`, `ask` or `deny`. The groups are the switches other harnesses show in their settings.

| Group | Tools |
|---|---|
| `web` | web_search, fetch, research, deep_research, http_request |
| `subagents` | scout, scouts, agent, hand_off, session_message, cluster_start, cluster_spawn, cluster_respawn, cluster_ask, workflow_run |
| `shell` | run, job_start, verify_fix, and every tool Penelope wrote (`tool_new`) |
| `write` | write, edit, unzip, undo, git_commit, pr_create |
| `computer` | computer, screen, cursor, clipboard |
| `create` | tool_new, skill_new, plugin_new, mod_new, factory_new, app_new, cluster_profile, workflow_new |
| `mcp` | mcp_call, mcp_install |
| `memory` | memory_note, memory_forget |

`config.json`:

```json
"permissions": {"web": "allow", "subagents": "ask", "tools": {"fetch": "deny"}}
```

A tool name under `tools` wins over its group within one layer; `/permissions` shows such overrides next to the group. Across layers the strictest level wins. A tool in no group (read, find, plan) has no switch.

## Layers

The strictest level wins, `deny` over `ask` over `allow`:

1. the settings (`permissions` in `config.json`);
2. the `permissions` of a cluster profile or factory, for the time of its run;
3. `PENELOPE_PERMISSIONS` in the environment of a child process (the MCP server of a `claude` turn, a cluster part).

The layer only narrows. A tool on `allow` still passes its old gates: the yes for a file change, the run policy, the tools of the work mode.

## The question

`ask` opens the shared question dialog, in the terminal and in Penelope Desktop:

- `No`: the call does not run, the model reads a refusal.
- `Yes, this time`: this call only.
- `Yes, for this session`: every call of the group in this chat. The grant is kept in `permission-grants.json` under the session id, so the MCP child of the next `claude` turn knows it; entries older than a week are dropped.
- `Yes, always`: writes `allow` into `config.json`.

Only the interactive main turn asks. A scout, a cluster part, a factory run or a detached workflow gets a refusal for `ask`. Before a scout, agent, hand-off, cluster or workflow starts, the main turn asks once whether helpers may use the web, when `web` is on ask. A denied tool is missing from the tool list the model sees.

With the `claude` backend, plugin MCP servers and ScreenCodec are attached straight to the claude command only when `mcp` or `computer` is `allow`. On `ask` the model reaches them through `mcp_call` and `screen`, which ask. `mcp_servers` with `probe` counts as `mcp`. A model cannot set, widen or remove the `permissions` of a profile through `cluster_profile`.

## Commands

```
penelope permissions                       show the groups
penelope permissions web deny              set a group
penelope permissions tools.fetch ask       set one tool
penelope permissions tools.fetch unset     the tool follows its group again
penelope permissions reset                 forget the yes answers of this session
penelope permissions json                  the rows for a settings screen
penelope factory permissions NAME web=allow write=deny
penelope factory permissions NAME --clear  the runs follow the settings again
```

`/permissions` and `/factory permissions` work the same in the terminal interface.

## Factories

A factory created through the clarify dialog turns the `rights` answer into permissions: `read-only` denies write, web, mcp and shell; `write files` allows write and shell; `network` allows web and mcp; `install packages` allows shell. Computer use and new extensions are denied. The model tool `factory_new` takes a `permissions` object, and the person sees it in the summary before the yes.

## Clarifying questions

`ask.clarify` sets how often the model asks back: `often` (default), `normal`, `rare`. Each question carries the model's guesses as options, the most logical first with `(Recommended)` at the end of its label. Without an answer the model takes the recommended option and says so.

## Built by the model

Penelope builds these from the chat. Each one waits for one yes in the question dialog.

| Need | Tool | The question offers |
|---|---|---|
| A job that repeats on a schedule | `factory_new` with `permissions` | create; a second question arms the timer |
| A job of several agents in fixed steps | `workflow_new`, then `workflow_run` | save, save and run, no; run, no |
| A capability no connected tool has | `tool_search`, then `mcp_install` | install and start it, install and keep it off, no |
| A sequence of tool calls that worked | skills are written on their own after 5 or more calls (`auto_skills`) | none |

`mcp_install` takes only a name from the model's own last `tool_search` list, so a page or tool result cannot slip in an argv. A run of `workflow_run` is its own process and outlives the turn; `penelope workflow runs` shows it. The `agents` mode now holds `factory_new`, `workflow_new`, `workflow_run`, `mcp_install`, `skill_new` and `skill`.
