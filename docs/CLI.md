# Command line reference

The command is `penelope`, version 0.13.5. The block of shell commands is of version 0.12.0, `penelope help` prints the newest list. Without arguments it opens the full screen interface. This page lists every shell command, then the keys and slash commands of the interface.

The binary has no `clap` definitions. `cli/src/main.rs` matches the arguments by hand and keeps one help text, `HELP`, with every command and flag. The block below is generated from that text by a script, so it cannot drift from the code. Regenerate it with `gen_cli.py REPO --inject docs/CLI.md`. Last generated on 2026-11-30: 143 help entries.

`penelope help`, `penelope --help` and `penelope -h` print the same text. `penelope --version` prints the version.

## Shell commands

<!-- cli:start -->
### Start and chat

```text
penelope                      chat with Penelope in the full screen interface
penelope chat --plain         chat line by line, without the full screen interface
penelope chat --resume N      go on with session N of the list
penelope ask "TEXT"           one question, one answer
penelope ask --json "TEXT"    the same turn as newline-delimited JSON events
penelope ask --mode NAME "TEXT"
penelope ask --continue "TEXT"   go on with the last session; --resume ID goes on with another
(piped stdin is added to the question as a fenced block)
                              one question in a work mode: chat, work, agents or code
penelope chat --mode NAME     start the chat in a work mode (shift+tab and /mode switch it)
penelope init                 create a .penelope folder in this directory
penelope setup [--here]       answer seven questions: models, who searches, privacy, policies, web search
penelope update [--check]     check the update server, or install a newer signed build
penelope doctor               check the programs and models Penelope needs
```

### Providers, login and models

```text
penelope providers            list the provider table and say per entry whether its key is set
penelope login laertes [--device]  sign in with the Laertes account; Penelope needs it (docs/CLOUD.md)
penelope login [NAME]         sign in to Claude, or store the API key of a provider
penelope logout NAME          remove the stored key of a provider
penelope auth                 the login status of Claude and the providers
penelope auth verify [ROLE]   one real request per model setting (main, weak or scout)
penelope audit                look for keys and plain-http leaks in the settings folder
penelope models [PROVIDER]   the chat models the provider reports, with its effort levels
penelope models refresh      fetch the model lists of all configured providers now (see PROVIDERS.md)
penelope route explain "TASK"  who would do the task (main, scout, workers, ...) and why
penelope provider use NAME [--role main|weak|scout] [--model MODEL] [--workspace ID] [--base-url URL]
                              write one model setting from the table to config.json; `laertes` answers "Laertes servers are not active yet" until `laertes_server.enabled` is true (docs/CLOUD.md)
penelope stats                how much tool output the weaker model kept away from the main model
penelope cost                 tokens and euro per role and model
penelope price MODEL IN OUT   set a price in dollars per million tokens
```

### Modes, permissions and checks

```text
penelope permissions [GROUP allow|ask|deny | tools.NAME LEVEL | reset | json]
                              switch tool groups: web, subagents, shell, write, computer, create, mcp, memory
penelope check [TEST [--run CMD] [--module CMD]] | check best TEST [N] [--files a,b] -- ISSUE | check gate|report|off
                              run a reproduction test on the original code and on the change; best-of-N tries your change first, then the smallest passing model fix
penelope undo                 take back the last change that the tools write or edit made to a file
penelope allow [list|clear]   confirmed shell commands for this project (values are masked)
penelope temp [ssd|ram]       where temporary files go: on the disk (default) or in memory; counts from the next start
penelope limits               what this PC carries at once (subagents, builds, jobs), what runs and what waits
penelope jobs                 list the background jobs of this folder
penelope jobs stop N          end background job N
penelope hooks                list the hooks of config.json
penelope diff                 what changed since the last commit
penelope tools                every tool with its arguments and the roles that may call it
penelope tool list            the tools Penelope wrote for this project
penelope tool call NAME JSON  call one tool through the same gate a model uses
penelope route                the roles, their tools and their models (config `route_gate`: `on` labels each task EASY or HARD with 8 examples before the first turn in `route: auto`; default `off`, see Paper 110)
penelope mode [NAME]          auto, manual, safe, review, privacy or power
```

### Memory and the whiteboard

```text
penelope memory map           show the memory map
penelope memory go QUERY      follow the map to a waypoint and print the notes on the way
penelope memory note [--path a/b] TEXT
                              store a rule or fact at a waypoint (without --path: filed by language or topic)
penelope memory unravel [N]   take back the last note, or the last N notes
penelope memory find QUERY    pointers to the nodes that hold an answer: id, title, one line, path (the memory_find tool)
penelope memory export --format json|obsidian [--include-person] PATH
                              the knowledge graph as JSON or as an Obsidian vault; level 3 (person) nodes only with the flag
penelope board               the whiteboard index: entries of this project that every part reads, pinned first, then the newest
penelope board show ID       one entry in full, with its readers
penelope board consolidate [--dry-run]
                              move pinned entries, twice-read decisions and facts and open questions into the memory, archive the board
penelope board wipe [--yes]  delete every entry of the board without moving anything (asks first)
penelope brain [--write]       the memory map as a graph; --write makes an Obsidian vault
penelope consolidate          take the lasting rules of the last session into the shared memory
```

### Search and research

```text
penelope input [install|enable|status]
                              a native Wayland pointer for ScreenCodec, without ydotool
penelope search [--engine E] [--topic web|science|code|news] [--recency day|week|month|year] [--fresh] WORDS
penelope search engine          every part of our own engine (laertes): ms and hits per source
                              search several engines, cache, rank, print up to 8 results
penelope search fanout on|off  ask every configured engine at once and merge the results
penelope search health [--probe]
                              the last call of each engine
penelope research QUESTION    search, read the best pages and print a cited report
penelope research --deep [--max-rounds N] [--budget EUR] QUESTION
                              deep research: plan, parallel researchers, gap loop, cited report, re-check, assumptions
penelope scout TASK           let the weaker model look something up with its own tool calls
penelope run [--ask QUESTION] COMMAND
                              run a command; long cargo, pytest, jest/npm, tsc and go output is shortened by rules (config `condense`: `rules` default or `model`), other formats by the weaker model; with --ask the weaker model answers the question from the rules text, and falls back to the rules text if it is not reachable; the full output is saved in a file whose project-relative path is returned
penelope screen tools         the tools ScreenCodec really offers
penelope screen demo URL      open a page and read it as text in one process
penelope screen hosts [add|remove HOST]
                              the websites the browser may open (* for every public one); a new one is asked for
penelope screen ACTION JSON   one ScreenCodec action, for example snapshot
penelope screen desktop-click TEXT
                              capture the real screen, click the element whose text matches TEXT, capture again
penelope screen grant         refused: the release is made in the desktop app or with /screen grant [MINUTES]
                              in the terminal interface, and it lives in the memory of that process
penelope screen status        released or not, and who acts
penelope screen launch PROGRAM
                              start a program (the person's desktop: needs the release and a yes)
penelope agents user-desktop  refused: set it in the terminal interface (/agents user-desktop NAME on|off) or the desktop app
penelope cursor X Y [--click] move Penelope's own cursor, or click there
```

### Clusters, factories, workflows and agents

```text
penelope cluster run GOAL [--profile NAME] [--shadow PROFILE] [--dry] [--sequential]
                              ask the orchestrator for clusters and run them; a shadow profile runs beside the first
                              cluster on the same task, in its own worktree, and its files are never merged; --dry
                              prints parts, model and an estimate, starts nothing
penelope cluster list        the cluster tree
penelope cluster status ID   one cluster with its parts, report and memory
penelope cluster profiles    the parts of every profile (built-in, .json or .cluster)
penelope cluster kill ID     stop a running cluster at once
penelope cluster dump ID     the state dump with the cause of a stuck cluster
penelope cluster respawn ID [EXTRA]
                              kill ID and start it again with the cause from its dump (at most 2)
penelope cluster advise [NAME] [--apply]
                              one suggestion per part and task type the validator rejected often, worst first;
                              --apply writes the suggested model into the profile for the next run and refuses a running cluster
penelope cluster profile NAME [JSON]
                              create or change a profile under .penelope/clusters/profiles
penelope factory new NAME --profile P (--every 3h | --at HH:MM | --cron "MIN HOUR DOM MON DOW") [--goal TEXT] [--dry] [--yes]
                              copy a cluster profile into a factory and show its operating-system timer; a cron schedule
                              takes numbers, lists 1,3, ranges 1-5, steps */15 and the names mon-fri and jan-dec
penelope factory list        the factories, schedules, runs and armed state
penelope factory install NAME [--dry] [--yes]
                              show the unit files; --yes writes them and enables the timer
penelope factory run NAME    run one factory now, through `cluster run`, without the interface
penelope factory stop NAME   stop the timer and remove its unit files; the profile stays
penelope factory suggest    the requests you made three times or more; Penelope offers a factory on the third time, never creates one
penelope factory approve [NAME] yes|no
                              answer the runs that wait for a yes (the spec asks for approval of each run) without the interface
penelope factory permissions NAME [GROUP=allow|ask|deny ...] [--clear]
                              what the runs of a factory may do; ask refuses in a timer run
penelope workflow run NAME|FILE [--yes] [--resume ID] [--args JSON] [--budget EUR]
                              run a workflow script; `workflow list` names them, `workflow runs` lists the runs,
                              `workflow status ID` shows one run, `workflow stop ID` ends it
penelope runs [--json]        the clusters, workflows and factories that run now, with their phase, parts and cost
penelope crew                 the eight model families and what does each job today
penelope agents               the agents written with $name(...)
penelope skills               the skills Penelope wrote for this project
penelope run-agent NAME --goal TEXT
                              run one stored agent
penelope orchestrate TEXT      run an agent from a $name(...) call or from a plain goal
penelope work new NAME [--isolated]   make a git worktree for one task under .penelope/worktrees
penelope work list            the worktrees and how many files changed
penelope work diff NAME       the patch the worker made, without touching the live tree
penelope work apply NAME      apply that patch to the live tree
penelope work remove NAME     remove the worktree (--force discards changes)
penelope ask --isolated TEXT  run one turn with `"edit_policy": "worktree"`: writes go to
                              `.penelope/worktrees/turn-<id>`, the judge reads the diff,
                              one apply question replaces every per-edit prompt
```

### Plugins, apps, mods and MCP

```text
penelope app list            installed apps with version, view and rights
penelope app install LINK|DIR|ZIP [--yes]
                              copy, clone or unpack an app, check the scripts, show the rights, install after a yes; --yes needs apps.allow_install
penelope app update NAME [--yes]
                              pull a git app in a staging copy, check it, replace the installed folder after a yes
penelope app on NAME         the app the launcher marks as chosen
penelope app off             no app is the chosen one; the folders stay
penelope app remove NAME     delete an installed app and its folder
penelope app show NAME       the TUI view of a built-in app, or the path of its HTML entry
penelope app open NAME       open an HTML app in the browser after refreshing its data snapshot (manifest data)
penelope plugin add DIR       register a plugin folder after a local check of its scripts (skills and MCP servers)
penelope plugin new NAME [--skill] [--mcp]
                              write a plugin skeleton (manifest and one example file) into .penelope/plugins/NAME and check it
penelope mod new NAME         write a mod skeleton into .penelope/mods/NAME and check it
penelope mod list             the mods of this project
penelope mod components       the interface components a mod can hide, rename or order
penelope mod show             the ui block of the active mod
penelope app new NAME         write an app skeleton into .penelope/apps/NAME and check it
penelope plugin list          show the registered plugins and whether the tools of their MCP servers are allowed
penelope plugin allow NAME    put the tools of a plugin's MCP servers on the allow list of the main model
penelope plugin deny NAME     take them off the allow list (the state of a new plugin)
penelope plugin update NAME   pull a git plugin, or re-read a local or ZIP plugin; a plugin that the check blocked is checked again
penelope plugin remove NAME [--delete]   take a plugin out of the registry; --delete also removes the folder
penelope plugin commands [NAME]
                              the slash commands of the plugins
penelope plugin command NAME [ARGS]
                              print the expanded prompt of one plugin command
penelope mcp list [--probe]   the MCP servers of the plugins, optionally with their tools
penelope plugin install LINK|NAME  clone a plugin from git, or take NAME / NAME@MARKETPLACE / owner/repo from the marketplaces of Claude Code; check it and register it
penelope plugin import        take over the plugins, skills and MCP servers of Claude Code and other harnesses on this PC
penelope plugin status [--probe]
                              what Claude Code has, what is imported, and per MCP server: tools found, callable, reason
penelope acp                  serve the Agent Client Protocol to Zed or Neovim on stdin and stdout
penelope mcp [--root DIR]     serve Penelope's tools as an MCP server on stdin and stdout
penelope mcp serve kerkis [--allow-person]   serve the Kerkis memory (memory_search, memory_find, memory_get, memory_add, memory_conflicts, memory_status)
penelope mcp serve vet [--scan-root DIR]     serve the skill and plugin scanner (vet_scan_path, vet_scan_text)
penelope mcp add NAME COMMAND [ARGS...] [--env KEY=VALUE] [--cwd DIR] [--allow]
penelope mcp add NAME --url URL [--header KEY=VALUE] [--allow]
                              register a standalone MCP server
penelope mcp remove NAME      remove a standalone MCP server
penelope mcp allow|deny NAME  put its tools on or off the allow list; allow reads and scans its tool list
penelope mcp scan NAME        scan the tool names, descriptions and schemas of a server for hidden orders
penelope mcp trust NAME       accept this exact tool list despite a finding or after a change
penelope mcp secrets          list secret values in MCP server configs by length, never the value
penelope mcp allow-tool SERVER TOOL
                              allow one tool of a server while the server keeps its default
penelope mcp deny-tool SERVER TOOL
                              deny one tool of an allowed server
penelope mcp call SERVER TOOL JSON
                              call one tool of an MCP server
penelope mitos bridge [--shared NAME] [--pool N] [--jobs DIR] [--trust 0|1] -- COMMAND [ARGS...]
                              put Mitos (index, describe, attachments, jobs) in front of any MCP server
penelope mitos status NAME    queue, revision and clients of a shared bridge
penelope mitos connect NAME   copy stdin and stdout to a shared bridge, for a client that starts commands
penelope serve [--bind HOST:PORT] [--allow-remote] [--print-config]
                              the local HTTP API: search, read, embed, rerank, redact
```

### Sessions and inbox

```text
penelope sessions [--all]     list the stored sessions, newest first; --all adds the archived ones
penelope sessions rename ID TITLE | archive ID | unarchive ID | pin ID | unpin ID | fork ID | delete ID --yes
                              manage a session; ID is a full id, an id prefix that only one session has, or #N for
                              line N of the list; fork copies the transcript and the history of an endpoint session;
                              delete also removes its checkpoints
penelope inbox [list|unread|read ID|read-all|clear|json]
                              the events of factories, clusters, workflows, the memory and other sessions (.penelope/inbox.jsonl)
penelope message TO TEXT      leave a message for another session; TO is a session id, a session title or all
```

### Measurement

```text
penelope eval TASKS.jsonl --setup large|large-subagents|cluster|cluster-cascade|cluster-split|agent-subagents|orchestrator|all [--hide-check] [--runs PATH]
                              run the eval tasks, measure checks, tokens, euro and wall time; writes docs/RUNS.md
penelope calibrate MODEL [--provider P] [--tasks FILE] [--n N] [--validate] [--out DIR] [--variants A,B] [--no-sandbox] [--no-save]
                              run the tasks in each variant (tool format, tool list, effort, prompt, round cap) and store
                              the best as .penelope/models/PROVIDER__MODEL.json; --validate compares it with the default, paired
penelope replay ID --model MODEL
                              re-run the stored prompts of an eval run read-only; no file changed, no command or check run
penelope privacy factory --out DIR [--seed N] [--count N]
                              write synthetic German business documents with known personal data
penelope privacy bench [--seed N] [--count N] [--file MARKED.txt] [--view raw|read|grep|crlf] [--model [--cloud]] [--misses N] [--json]
                              recall and precision of the privacy filter per kind of personal data
penelope privacy scan FILE... masks the privacy filter would set in any file, per 1,000 lines
penelope privacy policy show | check FILE | test TEXT
                              the local privacy policy: files read, rules and where they came from (values are not printed); check a file; run a text through the rules
```

### Commands the dispatcher knows without a help line

`penelope bench-turns`, `penelope calibrate-one`, `penelope map`, `penelope note`, `penelope plugins`, `penelope ready`, `penelope rules`

<!-- cli:end -->

`bench-turns` and `calibrate-one` are internal measurement helpers. The other names in the last list are the shell form of slash commands of the interface.

## Examples

```bash
penelope setup --here                          # .penelope/ in this folder, seven questions
penelope ask "Run the tests and tell me what fails"
penelope ask --json "run the tests"            # newline-delimited events for CI and editors
penelope provider use ollama --role weak --model qwen3:8b
penelope memory note --path java/microservices/api "REST endpoints use plural nouns"
penelope search "ratatui terminal library"
penelope research "How does tokio select work?" --depth standard --pages 4
penelope cluster run "build the thing" --dry   # parts, model and an estimate, nothing starts
penelope factory new nightly --profile coding --cron "0 9 * * 1-5"
penelope work new task-1                       # a git worktree on branch agent/task-1
penelope eval tasks.jsonl --setup cluster-cascade
penelope mcp add NAME COMMAND [ARGS...] --allow
```

The `$` in an agent call needs quotes in a shell: `penelope orchestrate '$name(goal="...")'`.

## The full screen interface

`penelope` opens it. `penelope chat --plain` keeps the line by line chat. A pipe on standard input or output selects the plain chat by itself. The painted picture is sent through the graphics protocol of kitty. It shows in kitty, Ghostty, WezTerm and Konsole. Other terminals and tmux show the name alone. `PENELOPE_PICTURE=off` switches it off, `PENELOPE_PICTURE=on` forces it. A terminal under 100 columns hides the side panel. A terminal without 24 bit colour gets the nearest of 216 colours.

| Key | Effect |
|---|---|
| `enter` | send the request |
| `alt+enter`, `ctrl+j` | new line in the request |
| `up`, `down` | earlier and later requests, stored in `.penelope/history.jsonl` |
| `page up`, `page down`, mouse wheel | scroll the transcript |
| `esc` | stop the running turn, or empty the input |
| `/` | list of commands, `tab` completes, `enter` runs |
| `ctrl+p` | command palette with search |
| `ctrl+o` | choose the main and the weaker model |
| `ctrl+n` | new session |
| `f2` | list of the stored sessions, `enter` opens one |
| `f3`, `f4` or `alt+left`, `alt+right` | the tab to the left or right |
| `alt+1` to `alt+9` | the tab with that number |
| `ctrl+b` | show or hide the side panel |
| `shift+tab` | next work mode (chat, work, agents, code) |
| `f1` | keys and commands |
| `f12` | save the screen as an SVG picture under `.penelope/screens/` |
| `ctrl+c` | empty the input, leave when it is empty |

Slash commands: `/new` (or F5), `/model` (`r` role models, `e` effort), `/providers` (connect a provider), `/sessions`, `/setup`, `/undo`, `/temp ssd|ram`, `/jobs`, `/scout [auto|web|offer|off]`, `/crew`, `/map`, `/go TEXT`, `/note TEXT`, `/btw TEXT`, `/rules [session|global] TEXT`, `/forge TOPIC`, `/new plugin|mod|factory|app DESCRIPTION`, `/unravel`, `/forget TEXT`, `/stats`, `/cost`, `/context TEXT`, `/route [auto|fixed]`, `/escalate`, `/tools`, `/agents`, `/orchestrate GOAL`, `/cluster GOAL [--profile NAME]`, `/clusters`, `/brain [write]`, `/mcp [probe|add NAME COMMAND|remove NAME|allow NAME|deny NAME|call SERVER TOOL JSON]`, `/screen tools|open URL|see|click ID|desktop|desktop-click TEXT|grant [MINUTES]|revoke|status|launch PROGRAM`, `/cursor X Y [click]`, `/export`, `/price MODEL IN OUT`, `/limit [EUR|off]`, `/auto`, `/learn`, `/skills`, `/consolidate`, `/mode [NAME]`, `/send MODE TASK`, `/back`, `/login [NAME]`, `/logout NAME`, `/auth [verify]`, `/rewind N`, `/budget [EUR]`, `/sandbox on|off`, `/permissions`, `/input [install|enable]`, `/audit`, `/update`, `/plugins`, `/plugin:command ARGS`, `/search fanout on|off`, `/doctor`, `/copy`, `/shot`, `/sidebar`, `/help`, `/quit`.

One prompt may hold several commands, separated by a newline or `;;`:

```text
/scout web;;/note tests run with cargo test
/btw the API host is staging.internal;;/cost
```

`@path` in a request attaches a compact context block: a short file whole, a long file as outline and first lines, a folder as a one-level tree. `@memory:topic` attaches the waypoint. `/context TEXT` shows the block before a model sees it. A `$name(...)` call runs an agent; see [`AGENTS.md`](AGENTS.md).

## Side panel

The side panel shows the woven square. Its loose thread at the lower right takes the colour of the mood.

| Mood | Face as text | Thread | When |
|---|---|---|---|
| awake | `[#|#]` | clay | ready for a request |
| thinking | `[#~#]` | blue | the main model works on its answer |
| working | `[#>#]` | blue | a tool runs |
| asking | `[#?#]` | red | a command or a file change waits for an answer |
| learned | `[#+#]` | white | a rule was stored in the memory map, for 4 seconds |
| asleep | `[#.#]` | grey | no key for 3 minutes |

Below the mark: tokens and turns of the session, the crew, the way through the memory map, the share of tool output kept away from the main model, ScreenCodec, plugins and the run policy.

<p align="center"><img src="screens/approve-file.png" alt="Question before a change to a file: the line with port 8080 is removed, the line with port 9090 is added" width="80%"></p>

## How a turn reaches the screen

- With the `claude` command the main model runs as `claude -p --output-format stream-json --include-partial-messages`. Penelope reads one JSON line per event and draws it when it arrives. See [`CLAUDE-BACKEND.md`](CLAUDE-BACKEND.md).
- The tools live in a second process, the MCP server `penelope mcp`.
- With an HTTP endpoint the tool loop runs inside Penelope: send the history, run the tool calls, send the results.
- A question about a command or a file travels as a file `ID.req` in `.penelope/approvals/`, the answer as `ID.ans`. No answer within 120 seconds counts as no.
- A finished block of text passes the privacy filter in `core/src/backend.rs` before the interface receives it.

The settings behind these commands are in [`SETTINGS.md`](SETTINGS.md).

## Samples

`penelope agents add FILE|DIR [--desktop] [--mcp]` stores an agent from a JSON file; the samples are `agents/screen-tester`, `agents/repo-reviewer` and `agents/mail-helper`. The other samples are `mods/midnight-loom`, `apps/project-pulse` (needs `apps.allow_install` and `apps.rights.files` in the config), `apps/token-budget`, `apps/cluster-view` and `factories/repo-health-check`. `cargo test -p penelope-cli --test samples_cli` installs and runs all of them against a local fake model in about 0.2 s.
