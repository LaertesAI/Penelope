# Agents and the crew

## Agents with `$`

```text
$builder(role=orchestrator,thinking=max,goal="Add a --version flag and a test",max_sub_agents=3,verify=true)
```

Settings: `role` (orchestrator, lead, worker, judge), `thinking` (max, high, medium, low), `goal` (optional), `max_sub_agents`
(1 to 8), `max_parallel` (1 to 4), `max_steps` (2 to 30), `budget_eur`, `model`, `verify`, `language`. The name and the
settings are stored in `.penelope/agents.json`; the goal is not. `$name(role=lead)` without a goal stores an agent that you talk to (next section); a plan needs a goal. The plan is inspect, work, check, report; a router
model may choose another plan inside the same limits. Each step runs on the model of its role with the tools of that
role. The side panel shows the subagents by the names of the run:

```text
CREW
lead          mimo-v2.6-flash · openai · ready
builder.plan  lead · sonnet · done
builder.work  worker · Haiku 5.5 Mid · working
builder.check judge · Argos 1 · in training
gold · Laertes model, in training
```

A Laertes family in a role is shown in gold and says `in training`; it is refused before a request is sent. Plug one
in for the display with `penelope provider use laertes --role judge --model "Argos 1"`.

<p align="center"><img src="screens/crew-0.11.0.png" alt="The crew panel: the lead and a named subagent, its model in gold because Argos 1 is in training" width="80%"></p>

## Conversations

An agent is not tied to one task. Clicking it opens its conversation like a session: you talk to it and give it new tasks over time. The conversation survives restarts.

```text
penelope agents chat NAME "TEXT"     one turn; prints the answer, the tools it used (stderr), tokens and list price
/agents chat NAME                    in the terminal interface: your lines go to the agent; /agents chat off leaves
```

Each turn runs with the agent's own role, model, policy and display, under its own actor (`cursor::Actor::agent`): the gates, the screen rules and the virtual desktop apply as for any agent run. One turn per agent runs at a time; a second message waits (messages from sessions) or is refused (the person's own).

| Path | Content |
|---|---|
| `agents.json` entry | `session` (id of the conversation, made on first use), `created_by`, `created_at` |
| `.penelope/agents/NAME/history.json` | the model history (`{kind, model, messages}`), compacted like a session when it grows |
| `.penelope/agents/NAME/conversation.jsonl` | what the person reads: `{t, role: user\|agent\|tool, from?, text?, name?, detail?, ok?, summary?}` |
| `.penelope/agents/NAME/memory.md` | the agent's own memory, at most 1,500 characters, in every later system prompt; the agent writes it with `agent_note` |
| `.penelope/agents/NAME/inbox.jsonl`, `replies.jsonl` | messages from sessions and the answers (`agent_send`, `agent_replies`) |

Functions for an interface (`core/src/agentchat.rs`):

```rust
pub fn send_message(ctx: &Ctx, name: &str, text: &str, cancel: Option<&AtomicBool>, on: &mut dyn FnMut(backend::Event)) -> Result<String, String>
pub fn send_message_report(.. same ..) -> Result<Report, String>   // Report {text, tokens_in, tokens_out, eur}
pub fn conversation(ctx: &Ctx, name: &str, limit: usize) -> Vec<Value>
pub fn activity_of_agent(ctx: &Ctx, name: &str) -> Value           // {activity, detail, ts}
pub fn is_busy(ctx: &Ctx, name: &str) -> bool
pub fn memory_of(ctx: &Ctx, name: &str) -> String
```

The events are the events of a session turn: `delta`, `thinking`, `text`, `tool_start`, `tool_end`.

## What agents do right now

While an agent works, the harness writes its latest coarse activity to `.penelope/agents-activity.json`, atomically, for the desktop animations:

```json
{"alice": {"activity": "writing", "detail": "edit calc.py", "ts": 1796154905}}
```

`activity` is one of `thinking` (the model answers), `reading` (read, grep, find, search, memory reads, screen snapshot, team_read), `looking` (screen actions, desktop capture, computer, cursor), `writing` (write, edit, notes, agent_create), `running` (run, jobs, verify, MCP calls), `talking` (team_post, agent_send, team_send, hand_off), `waiting` (asks the person), `idle`, `failed`. `detail` is one line of at most 60 characters with secrets masked. `agents::rows_json` carries the same object per agent as `activity`, plus `busy`, `session`, `created_by`, `created_at` and `teams`. A state other than `idle` or `failed` without a live turn reads as `idle`.

## Teams and messages between agents

Agents talk to each other only inside a team, through its chat. See `TEAMS.md`. Sessions (chat, code, work and agents mode) talk to a team with `team_send` and `team_read`, and to one agent with `agent_send` and `agent_replies`.

## Agents that sessions and factories create

`agent_create(name, role, goal?, thinking?, model?, max_sub_agents?, max_parallel?, max_steps?, budget_eur?, verify?, language?, mcp?, email?, mail_access?, allowed_apps?)` is a tool of chat, code, work and agents mode and of factory runs. The entry records `created_by` as `session:ID` or `factory:NAME`. An agent that exists is never changed. What the person alone decides stays off and cannot be set by the tool: `user_desktop` and `virtual_desktop` stay off, `mail_access` is `none` or `ask` (`allow` is refused by the schema), `execution_host` is `local` and `allowed_apps` is at most `browser_sandbox`. `budget_eur` defaults to 2 and is at most 10 (0, no limit, is the person's choice). The person widens these in the settings or with `penelope agents desktop` and the terminal interface. An agent cannot create agents. The gate counts `agent_create` as `install`: a tainted session needs the person's yes.

Settings in `config.json`: `agents.wake` (false stops the background wake after `agent_send` and `team_send`), `agents.tools` (a list of tool names that narrows every agent turn; without it a turn that a message starts, a team pump or the inbox, gets the lean set read, grep, edit, write, run, team_post, team_read, agent_note, and `["*"]` gives it every tool).

## The virtual desktop

An agent with `virtual_desktop` on (`penelope agents desktop NAME on`) that runs on this PC gets its own X display for each run: `Xvfb :N -screen 0 1920x1168x24 -nolisten tcp` on the first free display from `:100`. The display and the process id go into `.penelope/agents/desktops/NAME/state.json`; Xvfb stops with the run. Its ScreenCodec starts with `DISPLAY=:N`, without `WAYLAND_DISPLAY` and `HYPRLAND_INSTANCE_SIGNATURE`, with a visible browser window, no uinput helper and an empty `XDG_CONFIG_HOME` (so a `chromium-flags.conf` for Wayland does not apply). Its pointer is `xdotool` on `:N`, never the person's pointer. After each screen action `screenshots/live.png` holds the display.

The agent works there without the person's release. It may only start programs from `allowed_apps` (`screen launch PROGRAM`). It cannot finish a purchase or a transfer, whatever the page says; it may send e-mail when `mail_access` is `allow`. A page of the person's desktop needs the release (`/screen grant` in the terminal interface, or the desktop app) or `/agents user-desktop NAME on`. See `PERMISSIONS.md`, section The cursor and the screen.

Without Xvfb the run goes on without a display and says so.

## The crew

Laertes plans one small model family per job. `penelope crew` prints this table with the settings of the folder.
None of the eight families is trained yet.

| Family | Job | Today in Penelope |
|---|---|---|
| Nostos | tool calling | the weaker model runs lookups as scout |
| Tiresias | router and decisions | fixed rules: safe list for commands, walk through the memory map |
| Utis | privacy and PII detection | fixed rules in `core/src/privacy.rs` |
| Aiolos | compression and summaries | the weaker model condenses long tool output |
| Argos | judge and scoring | not in use |
| Klea | data filter | not in use |
| Telemach | coding and agents | the main model |
| Proteus | ML engineering | not in use |

## Example agents and the screen tool

The folder `agents/` holds three agents in the format of `penelope agents add FILE|DIR` (a JSON object, a folder reads `agent.json`): `screen-tester` (role lead, virtual desktop, `browser_sandbox`), `repo-reviewer` (role judge, no tool that writes) and `mail-helper` (`mail_access: ask`). Each has `README.md` and `README.de.md`. The goal of the file becomes the first line of the agent's memory. A file cannot set `user_desktop`, `mail_access: allow`, a hosted machine or an app beyond `browser_sandbox`; the person sets those. The desktop is opt-in (`--desktop`), a file names MCP servers only with `--mcp` and only configured ones, and vault sites count only with `--vault`.

An agent that needs the screen keeps `screen` and `cursor` whatever its role is: it has a virtual desktop, or `agents.tools` in the person's own `~/.penelope/config.json` lists `screen` (a project config does not count). Before this, a worker or judge had no screen tool, and with the claude command as backend the agent clicked nothing. The claude command already reaches Penelope's MCP server, so the grant travels there as `PENELOPE_SCREEN=1` (`route::with_screen`, `agents::claude_env`); an API model gets the tools in its list. Team turns keep the lean tool set plus the two screen tools. Tests: `cli/tests/samples_cli.rs` and the unit tests in `core/src/agentchat.rs` and `core/src/agents.rs`.
