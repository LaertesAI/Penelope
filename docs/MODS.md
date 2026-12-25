# Mods

A mod is a folder `.penelope/mods/NAME/` with a manifest `.penelope-mod.json` (or `mod.json`). There are two kinds.

- A look mod changes colours, texts and order. One is active at a time: `/mod on NAME`, `/mod off`. It runs no code.
- A function mod names `main`, a JavaScript file. Any number of them run beside the look mod, in Penelope Desktop only.

## First example

`penelope mod new hello` writes this. Then switch it on in Penelope Desktop under Einstellungen > Mods.

`.penelope/mods/hello/.penelope-mod.json`:

```json
{"name": "hello", "version": "1.0.0", "description": "shows the last answer time",
 "main": "main.js", "permissions": ["events", "ui"]}
```

`.penelope/mods/hello/main.js`:

```js
penelope.on("answer_end", ({ ok, ms }) => {
  penelope.ui.set("status", { text: (ms / 1000).toFixed(1) + " s", title: ok ? "Last answer" : "Failed" });
});
```

`penelope mod new NAME --look` writes a look mod instead. Two examples with a use lie in `mods/`: `turn-meter` (time, tokens and cost per answer and per day) and `snippets` (`/snip save NAME TEXT`, one click into the input).

## Places

| Slot | Where | Right |
| --- | --- | --- |
| `sidebar` | above Einstellungen in the side bar | `ui` |
| `header` | the top bar, before Overview | `ui` |
| `composer` | the bar under the input; the icons of the input stay | `ui` |
| `status` | a line under the input | `ui` |
| `message` | an entry in the right-click menu of a message | `ui` |
| `panel` | a box in the side bar with a title, lines and buttons | `panels` |

`penelope.ui.set(slot, item)` draws, `penelope.ui.set(slot, null)` removes. `slot/ID` adds a second item in one slot, 12 items per mod at most. An item is `{text, title, badge, disabled}` (80, 200 and 8 characters). A panel is `{title, lines: [text], buttons: [{id, text}]}` (20 lines, 12 buttons). Everything is shown as text; a mod sends no HTML.

A slash command is `penelope.commands.register(name, description, fn)` with the right `commands`. A built-in name stays built in.

### Icons

`ui.icons` maps a place to an SVG file of the mod, for a look mod and a function mod.

```json
"ui": {"icons": {"nav.memory": "brain.svg", "slot.status": "clock.svg"}}
```

The places: `nav.blobs`, `nav.factories`, `nav.memory`, `nav.apps`, `nav.settings`, `header.sidebar`, `header.menu` replace an icon of the app. `slot.sidebar`, `slot.header`, `slot.composer`, `slot.status`, `slot.message`, `slot.panel` give the items of the mod an icon (the message menu shows text only).

The SVG is read and written again by the core. Allowed elements: `svg`, `g`, `path`, `circle`, `ellipse`, `rect`, `line`, `polyline`, `polygon`. Allowed attributes: shapes, sizes, stroke, fill, opacity, transform. Refused: `script`, `style`, event attributes, `href`, `url(`, entities, declarations, text. At most 8 KB and 200 elements. Every colour becomes `currentColor`.

## Events

`penelope.on(name, fn)` and `penelope.off(name, fn)`. App events need the right `events`.

| Event | Data |
| --- | --- |
| `session_open` | `{session}` |
| `answer_start` | `{session}` |
| `answer_end` | `{session, ok, ms, tokens_in, tokens_out, eur}`, with `read:messages` also `text` |
| `tool_start` | `{name}` |
| `tool_end` | `{name, ok}` |
| `message_sent` | `{length}`, with `read:messages` also `text` |
| `blob_state` | `{agent, state}` |
| `team_message` | `{from}` |
| `theme_changed` | `{theme}` |
| `project_changed` | `{name}`, the folder name without its path |
| `click` | `{slot, id}`, in the message menu also `message: {role}`, with `read:messages` also `message.text` |
| `command` | the arguments go to the function given to `commands.register` |

`blob_state` and `team_message` come from what the window reads: agent turns it streams, and the agent and team lists while the Blobs view or the Overview is open. A change nobody looks at is not reported.

Own events: `penelope.emit("done", data)` reaches every mod that listens to `mod:NAME:done`, where `NAME` is the folder of the sender.

## API

| Call | Right | Effect |
| --- | --- | --- |
| `penelope.on`, `off` | `events` for app events | listen |
| `penelope.emit(name, data)` | none | own event |
| `penelope.ui.set(slot, item)` | `ui`, `panels` | draw or remove |
| `penelope.ui.toast(text)` | none | short notice, one per 3 s |
| `penelope.commands.register` | `commands` | slash command |
| `penelope.storage.get(key)`, `set(key, value)` | `storage` | promise; 64 KB per mod; `null` removes a key |
| `penelope.composer.insert(text)` | `composer` | adds text to the input within 10 s after a click or command of the person, once; never sends |

## Rights

The manifest lists them in `permissions`: `events`, `read:messages`, `ui`, `panels`, `commands`, `composer`, `storage`.

- When a function mod goes on for the first time, Penelope Desktop shows each right as a sentence and asks.
- The yes is for the hash of every file of the mod. One changed byte stops the mod at the next load and asks again.
- The yes lies in the state folder (`~/.penelope/state/mods-consent.json`). No file tool of a model writes there, `/mod on` and `penelope mod on` refuse a mod with code, and a file in the project cannot switch code on.
- The yes is given in the window. A model that controls the screen with the right `screen` could click it, like any other dialog.

## Limits

The code runs in a Web Worker inside an iframe with `sandbox="allow-scripts"` (no origin of its own) and `default-src 'none'; connect-src 'none'`. The worker has no `window`, `document`, Tauri, network, WebRTC, database or nested worker. `scripts/mod-sandbox-test.mjs` (Chromium) and `scripts/mod-sandbox-test.py` (WebKitGTK) in Penelope Desktop check this.

Never possible: answering an approval, changing a safety setting, reading the vault, sending a prompt without a click of the person.

A mod is stopped with a notice when it does not start or stops answering for three checks (about 8 s), sends more than 200 messages in a second (or 50 per second for longer), sends a message over 32 KB, or ends with a syntax error. A mod folder holds at most 100 files and 2 MB, no link, and `main` at most 256 KB. Without a running mod nothing is created; one flag is tested per command of the window.

A function mod may not carry `theme`, `layout`, `keys`, `picture` or a `ui` field other than `icons`.

## Terminal

Function mods do not run in the terminal. It has no JavaScript engine with a closed frame, and the hooks of `config.json` are shell commands with the rights of the person. A mod that could add a hook would run any program without the sandbox above, so mods cannot name hooks. Hooks the person writes into `config.json` stay as before.

## Look mods

One mod is active at a time. `/mod off` restores everything from before.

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

Penelope Desktop applies `tokens`, `css`, `icons`, and `hide` and `labels` for the parts its window still has: `header.brand`, `header.env`, `header.cost`, `rail`, `rail.chat`, `rail.cluster`, `rail.memory`, `rail.workflows`, `sessions`, `chat.modes`. It does not apply `order`, `density` or `panels` yet, and the other desktop ids of the table below have no part in the window. The terminal applies every field of its own ids.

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

An unknown id in `hide`, `labels` or `order` refuses the whole mod. The error names the valid ids. `composer` cannot be hidden, because the person needs it to leave a mod. Labels take effect on `home.logo`, `home.tagline`, `sidebar.header`, every `panel.*` section, `composer` (the placeholder) and `composer.meta` (the word Penelope) in the terminal. Penelope Desktop applies labels to the parts named above.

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
- The context bar shows the window of the main model: `main.context_limit`, else what the provider reported, else the shipped list; an unknown model gets `route_context_limit`.

## File changes in the chat

A successful `write`, `edit` or `undo` card shows `path +A −R` with the real line counts. Alt+d opens or closes the diff of the newest change. A turn that changed files ends with one line `N files changed +A −R`.

The core event carries the counts: `ToolEnd { id, ok, summary, path?, added?, removed?, diff? }`. The fields are left out of the JSON when the call changed no file. In `penelope ask --json` the line `{"event": "tool_end", ...}` gets the same `path`, `added`, `removed`, `diff` keys. With the claude command as backend the counts come from its own `Edit`, `MultiEdit` and `Write` calls.

## Sample mod and the sample test

`mods/midnight-loom` is the example look mod (theme, compact layout, one label, a CSS file). `cli/tests/samples_cli.rs` copies it into a temporary project and runs `penelope mod list`, `on`, `show`, `off`. The same test file installs the example apps in `apps/`, runs the factory profile in `factories/repo-health-check` once with a fake model and adds the three example agents in `agents/`, all without network and without a timer.
