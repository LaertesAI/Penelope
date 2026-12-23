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
- `Yes, for this session`: every call of the group in this chat. Another chat asks again, also in the same window or process. The grant is kept in `permission-grants.json` under the session id, so the MCP child of the next `claude` turn knows it; entries older than a week are dropped.
- `Yes, always`: writes `allow` into `config.json`.

Only the interactive main turn asks. A scout, a cluster part, a factory run or a detached workflow gets a refusal for `ask`. Scouts, cluster parts and the steps of a workflow run work with the session answers of the chat that started them, so a `Yes, for this session` in the chat counts there; `Yes, this time` stays with its one call. What narrows the caller (a profile, the approval mode of an agent) narrows the workflow run too. A stored agent is a chat of its own, also as a step of a workflow, and works with its own answers. Before a scout, agent, hand-off, cluster or workflow starts, the main turn asks once whether helpers may use the web, when `web` is on ask. A denied tool is missing from the tool list the model sees.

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

## The cursor and the screen

Defaults: `screencodec.desktop` is `ask` (reading the real desktop asks the person; pages and pictures need no setting) and `screencodec.desktop_input` is `off` until the person releases the cursor. Both settings take `off`, `ask`, `on` or a boolean; any other value means the default and `penelope doctor` reports it. The system prompt tells the model one line about the true state (available, asks first, off by `permissions.computer`, not in this mode, not installed), and every refusal names the setting and what to do instead.

The group `computer` covers `screen`, `cursor` and `computer`. Three more rules decide who may use the person's real desktop.

**Who acts.** Every screen call has an actor: an `agent` (name as label), a `factory` run (name as label) or the interactive `session` (session title, else "Penelope"). Agents and factory runs are autonomous. The desktop app draws the cursor with this small label from `state/cursor.json` (`x`, `y`, `label`, `actor`, `agent`, `display`, `click`, `ts`), which every cursor move and click rewrites.

**The release.** Input on the person's real desktop (the `cursor` tool, `screen desktop_click`, a `desktop` capture while `screencodec.desktop_input` is on, `screen launch`) fails until the person releases the cursor: `/screen grant [MINUTES]` (default 15) and `/screen revoke` in the terminal interface, or the button in the desktop app. The release lives in the memory of that process (`decisions`). A child process of a claude turn asks its parent over a Unix socket in a private folder; the socket answers and has no command that sets anything. `state/screen-grant.json` is a copy for display and decides nothing, so a file a model wrote releases nothing. `penelope screen grant` and `penelope agents user-desktop` do not exist in the plain CLI for the same reason. No release is needed for:

| Actor | Why |
|---|---|
| an agent on its own virtual display (`virtual_desktop` on, Xvfb running) | the input never reaches the person's pointer |
| an agent with `"user_desktop": true` in `agents.json` | the person set that toggle (`/agents user-desktop NAME on` in the terminal interface, or the desktop app); `write`, `edit`, MCP file tools and `run` refuse `agents.json` |
| a factory whose permissions allow `computer` | the person chose it in the factory's rights |
| the person in the terminal interface or the desktop app (`/cursor`, `/screen desktop-click`) | the person is the hand, in process. The environment never names a person: `PENELOPE_ACTOR` accepts only an agent or a factory, and a display only when a live Xvfb of that agent is behind it |

**The taint gate.** After outside text entered a session, a screen call used to end as `E:TaintedSink desktop`, so no agent turn ever clicked. The input actions `click`, `type`, `select`, `key`, `scroll` and `desktop_click`, the `cursor` click and the `computer` task are now exempt on the agent's own display or under a valid release. The reason: on a screen the dangerous clicks are not decided by the taint but by ScreenCodec, which returns a code for every risky click (payment, transfer, sign-in, delete, messages) and runs it only after `confirm`; that answer comes through the channel below. `launch`, `confirm`, a capture without input and every other sink class (shell, network, memory, delegate, install) keep their gate.

**The confirm channel.** ScreenCodec always starts with `SDL_MCP_CONFIRM_DIR=state/screen-confirm/ACTOR/`. It writes `pending.json` (`code`, `summary`, `risk`, `reason`) there and runs `confirm` only when the file `approved` holds the code. Only Penelope writes `approved` and `declined`, and only after the person's yes in the registry of the person's process (`/screen yes CODE` in the terminal interface, the approval bar in the desktop app). A file of that name that exists before the check is removed and decides nothing. The raw `screen call` may use only `screen`, `zoom` and `image`; every acting tool goes through its typed action. `write`, `edit`, MCP file tools, `run` and `job_start` refuse the state folder, `agents.json`, `factories.json` and `config.json` (the check on commands is best effort).

| Pending click | Autonomous actor | Person's session |
|---|---|---|
| payment or transfer (or the risk word pay, buy, order, checkout, transfer) | `declined`, "Agenten dürfen keine Käufe oder Überweisungen abschließen." | asks the person |
| sending messages, agent with `mail_access` allow | `approved` | asks the person |
| anything else | asks the person, else refused | asks the person |

The person answers in the terminal with y or n, or in the approval dialog of the full screen interface. The desktop app (`PENELOPE_DESKTOP=1`) may instead write `approved` or `declined` itself; Penelope waits up to 120 seconds. With nobody to ask, the click is refused.

**Programs.** `screen launch PROGRAM` starts a program on the agent's display only when `agents::app_allowed_for_agent` allows it (`allowed_apps`, `mail` with `mail_access` allow, everything for a hosted agent). On the person's desktop it needs the release and the person's yes.

## Clarifying questions

`ask.clarify` sets how often the model asks back: `often` (default), `normal`, `rare`. Each question carries the model's guesses as options, the most logical first with `(Recommended)` at the end of its label. Without an answer the model takes the recommended option and says so.

## Built by the model

Penelope builds these from the chat. Each one waits for one yes in the question dialog.

| Need | Tool | The question offers |
|---|---|---|
| A job that repeats on a schedule | `factory_new` with `permissions` | create; a second question arms the timer |
| A job of several agents in fixed steps | `workflow_new`, then `workflow_run` | save, save and run, no; run, no |
| A capability no connected tool has | `tool_search`, then `mcp_install` | install and start it, install and keep it off, no |
| A skill, workflow or factory after a turn with a signal (`auto_skills`, `suggest_builds`) | one offer in the chat and the inbox, built through the paths of `skill_new`, `workflow_new` or `factory_new` | build it, no thanks; the factory timer stays off |

`mcp_install` takes only a name from the model's own last `tool_search` list, so a page or tool result cannot slip in an argv. A run of `workflow_run` is its own process and outlives the turn; `penelope workflow runs` shows it. The `agents` mode now holds `factory_new`, `workflow_new`, `workflow_run`, `mcp_install`, `skill_new` and `skill`.
