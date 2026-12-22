# Work modes

Penelope has four work modes: `chat`, `work`, `agents` and `code`. A mode sets the tools, a part of the system prompt, the default model, the effort and the cost route of one chat. The modes can give tasks to each other.

A work mode is not the policy preset of `/mode auto|manual|safe|plan|review|privacy|power`. The preset sets the gates for commands and file changes. The work mode sets what the model can reach. Both apply, and a work mode can only narrow the tools, never widen what the policy allows. `/mode` takes both kinds of name.

## Access levels, approvals and run policy

Three layers decide what a model may do. Each layer only narrows the one before it.

**1. The policy preset.** `/mode NAME` or `penelope mode NAME` writes six fields into `config.json`. There are seven presets:

| Preset | `delegate` | `run_policy` | `edit_policy` | `auto_learn` | `privacy` | For |
|---|---|---|---|---|---|---|
| `auto` (default) | `auto` | `safe` | `ask` | on | `rules` | searches go to the scout, safe commands run, a file change asks |
| `manual` | `off` | `safe` | `ask` | on | `rules` | the lead does every step itself, no scout |
| `safe` | `off` | `safe` | `never` | off | `rules` | read-only: no file change |
| `plan` | `off` | `safe` | `never` | off | `rules` | read-only; the model ends with a plan, `/plan approve` lets it act |
| `review` | `auto` | `safe` | `ask` | on | `rules` | like `auto`, and an agent always adds the judge step |
| `privacy` | `off` | `safe` | `ask` | off | `pii` | the PII level on every text, no scout, no auto-learning |
| `power` | `auto` | `all` | `all` | on | `rules` | every command and change runs without a question; use a throw-away folder |

**2. The run policy and the approval.**

- `run_policy` is `safe` or `all`. `safe` runs read-only and build commands from a list of 25 programs without shell operators. A command with `|`, `;`, `&&`, `>` or `sudo` always asks. `all` runs every command.
- `edit_policy` is `ask`, `all` or `never`. `ask` shows the diff of every change to a file and waits for a yes. `never` refuses every change.
- A question travels as a file `ID.req` in `.penelope/approvals/` and the answer as `ID.ans`. No answer within 120 seconds counts as no. The answers are: run once, allow all in this session, or refuse. A confirmed command is kept hashed for this project (`penelope allow` lists them, values masked).
- `/sandbox on` runs every shell command through bubblewrap: read-only root, the working folder writable, private `/tmp`, no network. That `/tmp` is a folder on the disk that goes with the command; with `"temp": "ram"` it is a RAM disk.
- Outside text (a web page, a tool result of level 0) cannot start a risky call without a yes, see [`KERKIS-GATES.md`](KERKIS-GATES.md).
- A scout, a cluster part and a factory run in a timer cannot ask, so a command that would ask is refused there.

**3. Permissions per group of tools.** `web`, `subagents`, `shell`, `write`, `computer`, `create`, `mcp` and `memory` each take `allow`, `ask` or `deny`. The strictest level of the settings, a cluster profile and the environment wins. See [`PERMISSIONS.md`](PERMISSIONS.md).

The work mode below sets which tools the model sees at all. It never widens what these three layers allow.

## The four modes

| Mode | For | Tools | Model and effort by default |
|---|---|---|---|
| `chat` | a plain conversation | `memory_find`, `ask_user` | the weaker model (`weak`), effort `low`, route `fixed` |
| `work` | documents, files, web search, deep research, attachments | file tools (`read`, `write`, `edit`, `unzip`, `undo`, `find`, `grep`, `tree`, `outline`, `json_query`), `web_search`, `fetch`, `research`, `deep_research`, `http_request`, `attachment_read`, `scout`, `scouts`, `run`, `run_detail`, `plan`, the memory tools, `skill`, `clipboard`, MCP tools, `hand_off` | the main model |
| `agents` | clusters, factories and workflows | the `cluster_*` tools, `agent`, `scout`, `scouts`, read-only file tools, `attachment_read`, the memory tools, `plan`, `ask_user`, `hand_off` | the main model |
| `code` | a repository | every tool, including `edit`, `git_commit`, `pr_create`, `check`, `verify_fix` and `hand_off` | the main model, and the cost mode of `route` |

`work` runs commands through the same gates as before: a command outside the safe list asks, and outside text from the web gates risky calls (see `KERKIS-GATES.md`). `agents` asks for every open limit and a final yes before it creates a cluster (see `QUESTIONS.md` and `CLUSTERS.md`). `chat` has no tool that changes anything.

The tool list also follows the setting `delegate`: with `auto` the main model hands searches to the scout, so `web_search` and `fetch` stay hidden from it even in `work`.

## Switching

| Where | How |
|---|---|
| Interface | `/mode chat\|work\|agents\|code`, or Shift+Tab to go to the next mode in the order chat, work, agents, code |
| Footer | `code · sonnet · high`: mode, model, effort |
| Side panel | the row `mode` shows the work mode and the policy preset |
| Command line | `penelope ask --mode code "TEXT"`, `penelope chat --mode work`, also with `--plain` |
| Several commands | `/mode code;;/check` runs both in order |

A switch keeps the session. The transcript gets a line `mode work · sonnet · high`, and a stored session opens in the mode of its last line. A new interface starts in `modes.default` (`code`), or in the mode of `--mode`. `penelope ask` without `--mode` runs without a work mode, as before.

Alt+E and `/effort` change the effort of the mode you are in. A mode that sets its own effort (`chat` does) keeps the level in `modes.NAME.effort`. Ctrl+E stays end of line.

## Settings

```json
"modes": {
  "default": "code",
  "chat":   {"model": "weak", "effort": "low", "route": "fixed"},
  "work":   {"model": "", "effort": "", "route": ""},
  "agents": {"model": "", "effort": "", "route": ""},
  "code":   {"model": "", "effort": "", "route": ""}
}
```

| Key | Values | Effect |
|---|---|---|
| `modes.default` | `chat`, `work`, `agents`, `code` | the mode a new interface starts in |
| `modes.NAME.model` | `""` or `main` keeps the main model; `weak` takes the weaker model; any other word is a model name on the provider of `main`; an object is a full model setting (`kind`, `base_url`, `model`, `api_key_env`, `effort`) | the model of the mode |
| `modes.NAME.effort` | `""` keeps the effort of the model; a level such as `low`, `medium`, `high`, `max` | the effort of the mode |
| `modes.NAME.route` | `""` keeps `route`; `fixed` or `auto` | the cost mode of the mode (see `ROUTING.md`) |
| `modes.NAME.tools` | a list of tool names, `*` for every tool, `-name` to take one away | replaces the default tool list. `["*", "-computer", "-screen"]` is code without the desktop tools. Tools Penelope wrote for the project are offered only with `*`. |

A removal (`-name`) wins over `*` in any order. An entry that names no tool is reported in `/mode` and when you switch. `modes.confirm_rights` (default `true`) turns the rights question of hand-offs on or off. An unknown `PENELOPE_MODE` in the environment of the MCP server falls back to `chat`, the smallest tool set.

A settings screen for these keys is planned. Until then edit `config.json`.

## Hand-offs between modes

The tool `hand_off(to_mode, task, context?)` gives a task to another mode.

1. Penelope opens a sub-session in the target mode on its own model, effort and tools.
2. The sub-session gets the task and the short `context` the caller wrote (at most 1,500 characters). It does not get the history of the caller.
3. For `agents` the task goes through the cluster runner. It asks the person for every open limit and for the yes, as `/cluster` does.
4. The full result is stored as a Mitos attachment (see `MITOS.md`). The caller receives one summary line and the attachment card, and reads ranges with `attachment_read`.

All modes share the memory graph, the notes and the attachment store of the folder.

Links are kept in `.penelope/handoffs.json`. One entry holds the mode and the session id on both sides, the depth and the task. A link is found from either session. `/mode` lists the hand-offs of the open session.

Guards:

- A hand-off from a model to a mode that has rights the caller lacks (`git_commit`, `pr_create`, `computer`, `screen`, `cursor`, the `cluster_*` writers, `tool_new`, `skill_new`, `plugin_new`, `mod_new`, `factory_new`, `app_new`) asks the person first. Without a way to ask it is refused. `/send` is the person's own act and asks nothing.
- In `chat` and `agents` the `claude` turn gets no plugin MCP server, and `chat`, `agents` and `work` get no ScreenCodec tools (`work` keeps plugin servers because it has `mcp_call`).
- A hand-off is a risky action of the class `delegate` when the turn holds outside text (level 0, such as a web page). The person must say yes. The sub-session starts with the same outside text, so its own calls are gated, and its result is stored at level 0. The output of `agents` clusters always counts as level 0.
- The depth limit is 2. A sub-session at depth 2 gets the refusal `NOT handed off. Hand-offs are 2 deep already`. A mode cannot hand off to itself.
- The transcript shows each hand-off as a tool line with the target mode and the task. Esc stops the turn and the sub-session with it.
- `chat` has no `hand_off` tool by default, because its tool set is two tools. Add `"hand_off"` to `modes.chat.tools` to allow it.

## The person hands off

`/send MODE TASK` hands a task to another mode from the interface:

```
/send code "fix the failing test in parser.rs"
```

Penelope builds the context from the last two exchanges of the transcript, runs the sub-session in the background and shows the result and the card. The interface then switches to the target mode. `/back` returns to the mode before `/send`. The next request there carries the card as data in the notes of the request, with its origin level. It is not text you typed, so the gates do not trust it, and an `@path` in it is not read. A result that may hold outside text taints the chat. The transcript keeps only your words. `/send` starts the sub-session with the taint of the chat. A hand-off that fails shows the real error; only a stop by the person reads as a stop. Esc or a "no" in a dialog drops the commands that wait behind it.

## Lines with several commands

Commands are split at `;;` or a new line, and run in order. A command that starts background work (`/cluster GOAL`) or opens a dialog (a clarify question, `ask_user`, an approval) holds back the rest of the line until the work ends and no dialog is open. `/cluster GOAL;;/graph` opens the graph after the cluster command is done. Esc drops the rest of the line.

## Not done yet

- The settings screen for `modes`.
- The `/workflow` command (the `agents` mode will use it when it exists).
- A hand-off from the MCP server of a `claude` turn cannot show a live view of the sub-session, only the result.
