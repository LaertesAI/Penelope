# Agents and the crew

## Agents with `$`

```text
$builder(role=orchestrator,thinking=max,goal="Add a --version flag and a test",max_sub_agents=3,verify=true)
```

Settings: `role` (orchestrator, lead, worker, judge), `thinking` (max, high, medium, low), `goal`, `max_sub_agents`
(1 to 8), `max_parallel` (1 to 4), `max_steps` (2 to 30), `budget_eur`, `model`, `verify`, `language`. The name and the
settings are stored in `.penelope/agents.json`; the goal is not. The plan is inspect, work, check, report; a router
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

## The virtual desktop

An agent with `virtual_desktop` on (`penelope agents desktop NAME on`) that runs on this PC gets its own X display for each run: `Xvfb :N -screen 0 1280x800x24 -nolisten tcp` on the first free display from `:100`. The display and the process id go into `.penelope/agents/desktops/NAME/state.json`; Xvfb stops with the run. Its ScreenCodec starts with `DISPLAY=:N`, without `WAYLAND_DISPLAY` and `HYPRLAND_INSTANCE_SIGNATURE`, with a visible browser window, no uinput helper and an empty `XDG_CONFIG_HOME` (so a `chromium-flags.conf` for Wayland does not apply). Its pointer is `xdotool` on `:N`, never the person's pointer. After each screen action `screenshots/live.png` holds the display.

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
