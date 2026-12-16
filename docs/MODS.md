# Mods

A mod is a folder `.penelope/mods/NAME/` with a manifest `.penelope-mod.json` (or `mod.json`). One mod is active at a time. `/mod on NAME` applies it, `/mod off` restores everything from before. A mod runs no code.

```json
{
  "name": "paper", "version": "1.0.0", "description": "a quiet look",
  "theme": {"ink": "#15131C"}, "picture": "picture.png", "layout": "side",
  "keys": {"sidebar": "ctrl+b"}, "startup": "paper is on",
  "ui": {
    "hide": ["tabs", "panel.plan"],
    "labels": {"home.logo": "ITHAKA", "panel.tokens": "SPEND"},
    "order": {"sidebar": ["panel.tokens", "panel.context"]},
    "density": "compact",
    "tokens": {"accent": "#E8825A", "radius": "6px", "font": "\"Inter\", sans-serif"},
    "css": "desktop.css",
    "panels": [{"id": "viewer", "title": "Viewer", "app": "viewer", "place": "side"}]
  }
}
```

Commands: `/mod list`, `/mod show` (the ui block of the active mod), `/mod components` (the ids below), `penelope mod components`, `penelope mod show`.

## The `ui` block

| Field | Value | Effect |
| --- | --- | --- |
| `hide` | list of component ids | The component is not drawn. The terminal gives its space to the rest. |
| `labels` | id to text, at most 80 characters, no control characters | Replaces the visible text of the component. |
| `order.sidebar` | list of `panel.*` ids | These side panel sections come first, in this order. The rest keep the order of the config. |
| `density` | `comfortable` or `compact` | `compact` removes the blank spacer lines. |
| `tokens` | name to value | Colours, radius and fonts of Penelope Desktop. |
| `css` | a `.css` file inside the mod folder, at most 64 KB | Extra style for Penelope Desktop, checked as below. |
| `panels` | up to 4 objects `id`, `title`, `app`, `place` (`side` or `bottom`) | Penelope Desktop shows an installed app in an extra panel. |

An unknown id in `hide`, `labels` or `order` refuses the whole mod. The error names the valid ids. `composer` cannot be hidden, because the person needs it to leave a mod. Labels take effect on `home.logo`, `home.tagline`, `sidebar.header`, every `panel.*` section, `composer` (the placeholder) and `composer.meta` (the word Penelope) in the terminal. Penelope Desktop applies labels to every desktop id.

### Tokens

| Token | Value |
| --- | --- |
| `accent`, `bg`, `surface`, `text`, `muted`, `line` | hex colour `#RGB`, `#RRGGBB` or `#RRGGBBAA` |
| `radius`, `font_size` | a size in `px` or `rem`, such as `8px` or `0.9rem` |
| `font`, `mono_font` | a font family of letters, digits, spaces, commas, quotes and hyphens, at most 120 characters |

### Stylesheet rules

The file must be a relative `.css` path inside the mod folder (no `..`, no absolute path, no link that leaves the folder) and at most 64 KB. A missing file is a warning. The text is refused when it holds `@import`, `expression(`, `javascript:`, `behavior:`, `-moz-binding`, `image-set(`, `src(`, `<`, a backslash outside a quoted string, or a `url(` that does not point to `data:image/` or to a `#fragment`. The checked text is inlined into `ui_json`.

### Panels

`panels.app` must be an app name (letters, digits, `-`, `_`, `.`). Whether the app is installed is checked when the mod goes on: a missing app is a warning.

## Components

`surface` says where the id exists. A front end ignores ids of the other surface.

| Id | Surface | What |
| --- | --- | --- |
| `tabs` | cli | the row of session tabs above the chat |
| `footer` | cli | the bottom row with the folder, the model and the version |
| `home.logo` | cli | the name PENELOPE on the start screen |
| `home.tagline` | cli | the line under the name on the start screen |
| `home.stats` | cli | the list of waypoints, walks, ScreenCodec and plugins on the start screen |
| `picture` | cli | the painted picture on the start screen and in the side panel |
| `sidebar` | cli | the whole side panel |
| `sidebar.header` | cli | the Penelope name and mood at the top of the side panel |
| `panel.subagents` | cli | the crew and the last scout, agent and hand_off calls with state and model |
| `panel.clusters` | cli | running clusters with state, parts done of total and cost |
| `panel.sessions` | cli | the last 5 sessions, the current one marked |
| `panel.context` | cli | context tokens used against the limit of the main model |
| `panel.tokens` | cli | tokens in and out, cost of the session and of the last turn, mode |
| `panel.plan` | cli | the steps of the running plan |
| `panel.memory` | cli | the way through the memory map, waypoints, learned notes |
| `panel.routed` | cli | output kept from the main model by the weaker model |
| `panel.plugins` | cli | ScreenCodec, cursor, plugins, clusters and run policy |
| `status` | cli | the line under the input with toast, spinner and "esc stops" |
| `hints` | cli | the key hints at the right end of the line under the input |
| `composer` | both | the input box (cannot be hidden) |
| `composer.meta` | cli | the line inside the input box with the model names |
| `transcript.tool` | both | the tool cards in the chat |
| `transcript.note` | cli | the status notes of the harness in the chat |
| `transcript.loom` | cli | the weaving block that shows while the model works |
| `atmosphere` | desktop | the moving background orbs |
| `header` | desktop | the top bar |
| `header.brand` | desktop | the name Penelope Desktop in the top bar |
| `header.sessions` | desktop | the button that opens the sessions pane |
| `header.env` | desktop | the button that opens the side panel |
| `header.model` | desktop | the model chip in the top bar |
| `header.cost` | desktop | the run cost in the top bar |
| `header.ask` | desktop | the Ask button in the top bar |
| `header.settings` | desktop | the Settings button in the top bar |
| `rail` | desktop | the navigation column on the left |
| `rail.chat` | desktop | the Chat entry of the rail |
| `rail.cluster` | desktop | the Cluster entry of the rail |
| `rail.files` | desktop | the Files entry of the rail |
| `rail.eval` | desktop | the Eval entry of the rail |
| `rail.workflows` | desktop | the Workflows entry of the rail |
| `rail.memory` | desktop | the Memory entry of the rail |
| `rail.settings` | desktop | the Settings entry of the rail |
| `rail.status` | desktop | the project line at the foot of the rail |
| `rail.account` | desktop | the Account button at the foot of the rail |
| `sessions` | desktop | the sessions pane next to the rail |
| `chat.head` | desktop | the title row of the chat with New chat and Sessions |
| `chat.modes` | desktop | the four modes Chat, Work, Agents, Code |
| `chat.stream` | desktop | the message list |
| `chat.empty` | desktop | the empty state of a new chat |
| `chat.asklog` | desktop | the log of answered questions |
| `composer.model` | desktop | the model chip under the input |
| `composer.effort` | desktop | the effort buttons under the input |
| `composer.route` | desktop | the route chip under the input |
| `composer.hint` | desktop | the Enter and command hint under the input |
| `side` | desktop | the whole side panel on the right |
| `side.subagents` | desktop | running scouts, agents and hand-offs |
| `side.clusters` | desktop | active and all clusters |
| `side.sessions` | desktop | the last five sessions |
| `side.context` | desktop | context against the limit of the main model |
| `side.tokens` | desktop | tokens and cost of the session and the last turn |
| `side.plan` | desktop | month and session budget |
| `side.memory` | desktop | memories |
| `side.routed` | desktop | escalation of the saving mode |
| `side.plugins` | desktop | background tasks and servers |
| `side.questions` | desktop | answered questions |
| `header.inbox` | desktop | the bell with the count of unread events |
| `header.screen` | desktop | the pill shown while the screen is in use |
| `inbox` | desktop | the panel of events under the bell |
| `inbox.list` | desktop | the list of events |
| `inbox.readall` | desktop | the button that marks every event read |
| `inbox.clear` | desktop | the button that clears the events |
| `chat.runs` | desktop | the run cards in the message list |
| `chat.note` | desktop | the message notes in the message list |
| `composer.edit` | desktop | the hint that the last message is being edited |
| `side.runs.agents` | desktop | run cards and tool calls in the Subagenten section |
| `side.runs.clusters` | desktop | cluster cards in the Cluster section |
| `sessions.list` | desktop | the session rows with their actions |
| `sessions.archive` | desktop | the toggle that shows archived sessions |

The desktop ids come from `ui/index.html` of Penelope Desktop. A test compares this table with the registry in `core/src/mods.rs` (`ui_components()`).

## `ui_json`

`penelope_core::mods::ui_json(ctx)` (also `api::mod_ui_json`) returns the data a front end renders:

```json
{"mod": "paper", "hide": ["tabs"], "labels": {"home.logo": "ITHAKA"}, "order": {"sidebar": ["panel.tokens"]},
 "density": "compact", "tokens": {"accent": "#E8825A"}, "css": ".brand { color: #fff }",
 "panels": [{"id": "viewer", "title": "Viewer", "app": "viewer", "place": "side"}],
 "components": [{"id": "tabs", "surface": "cli", "what": "..."}]}
```

With no active mod every field except `components` is `null`. A mod without a `ui` block gives empty lists and objects, `"density": "comfortable"` and `"css": null`.

## Side panel settings

The terminal side panel is a list of collapsible sections: `subagents`, `clusters`, `sessions`, `context`, `tokens`, `plan`, `memory`, `routed`, `plugins`. The settings live in `config.json`:

```json
{"panel": {"open": true, "side": "right", "width": 34,
           "sections": {"subagents": true, "clusters": true},
           "collapsed": ["plan"], "order": ["subagents", "clusters", "sessions", "context", "tokens"]}}
```

- `width` is 24 to 60. A mod with `"layout": "compact"` narrows the panel to 28.
- `/panel on|off|left|right|width N|show ID|hide ID|collapse ID|expand ID` changes the settings. `/panel` alone prints them.
- F8 marks the next section, F9 collapses or expands the marked one, a click on a title does the same. The choice is kept in `config.json`.
- The mod ids `panel.*` in `ui.hide` and `ui.order.sidebar` apply on top of the config.
- `api::panel_json(ctx)` returns `{"open", "side", "width", "sections": {id: bool}, "collapsed": [id], "order": [id], "ids": [id], "min_width", "max_width"}` with every default filled in. `api::panel_save(ctx, patch)` takes any of `open`, `side`, `width`, `sections` (merged), `collapsed`, `order` and writes nothing when one field is wrong.
- The context bar uses `main.context_limit` when the config has it, 200000 for a Claude model, else `route_context_limit`.

## File changes in the chat

A successful `write`, `edit` or `undo` card shows `path +A −R` with the real line counts. Alt+d opens or closes the diff of the newest change. A turn that changed files ends with one line `N files changed +A −R`.

The core event carries the counts: `ToolEnd { id, ok, summary, path?, added?, removed?, diff? }`. The fields are left out of the JSON when the call changed no file. In `penelope ask --json` the line `{"event": "tool_end", ...}` gets the same `path`, `added`, `removed`, `diff` keys. With the claude command as backend the counts come from its own `Edit`, `MultiEdit` and `Write` calls.

## Sample mod and the sample test

`mods/midnight-loom` is the example mod (theme, compact layout, one label, a CSS file). `cli/tests/samples_cli.rs` copies it into a temporary project and runs `penelope mod list`, `on`, `show`, `off`. The same test file installs the example apps in `apps/`, runs the factory profile in `factories/repo-health-check` once with a fake model and adds the three example agents in `agents/`, all without network and without a timer.
