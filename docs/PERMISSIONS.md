# Permissions

One field per group of tools, each `allow`, `ask` or `deny`. The groups are the switches other harnesses show in their settings.

| Group | Tools |
|---|---|
| `web` | web_search, fetch, research, deep_research, http_request |
| `subagents` | scout, scouts, agent, hand_off, cluster_start, cluster_spawn, cluster_respawn, cluster_ask |
| `shell` | run, job_start |
| `write` | write, edit, unzip, undo, git_commit, pr_create |
| `computer` | computer, screen, cursor, clipboard |
| `create` | tool_new, skill_new, plugin_new, mod_new, factory_new, app_new, cluster_profile |
| `mcp` | mcp_call |
| `memory` | memory_note, memory_forget |

`config.json`:

```json
"permissions": {"web": "allow", "subagents": "ask", "tools": {"fetch": "deny"}}
```

A tool name under `tools` wins over its group. A tool in no group (read, find, plan) has no switch.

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
- `Yes, for this session`: every call of the group until the process ends.
- `Yes, always`: writes `allow` into `config.json`.

Where nobody can answer (a factory timer, `penelope ask` without a dialog), `ask` refuses. A denied tool is missing from the tool list the model sees.

## Commands

```
penelope permissions                       show the groups
penelope permissions web deny              set a group
penelope permissions tools.fetch ask       set one tool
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
