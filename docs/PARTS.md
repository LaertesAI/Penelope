# Parts and tools

Every part of Penelope with the version that added it and what real use it has. The rows are of 2026-12-01, version 0.12.0. The tool count (98) is of 2026-12-23, version 0.13.5, from `spec::TOOLS` in `core/src/spec.rs`.

"Since" names the version that added the part. "Real use" counts runs with a real model.

| Part | What it does | Since | Real use |
|---|---|---|---|
| Routed tool output | `run` executes a shell command. Output over 40 lines goes to the weaker model and comes back as at most 12 lines. The raw output stays on disk under a run id. | 0.1 | yes |
| Web pages | `fetch` loads a page and the weaker model answers one question from it. The page text never enters the main model. | 0.1 | 1 page |
| Memory map | Notes live at waypoints under `.penelope/memory/`. A lookup follows signposts one level at a time and never searches all notes. A finished walk is stored, so the same request jumps to its waypoint. | 0.1 | 3 runs |
| MCP server | `penelope mcp` offers all 98 tools to any MCP client. | 0.1 | every turn |
| MCP management | `penelope mcp add/remove/allow/deny/list/call` manages standalone servers next to the plugin servers. | 0.11 | 1 test, live echo server |
| Local HTTP API | `penelope serve` answers `/search`, `/read`, `/embed`, `/rerank`, `/redact` and `/whoami` on loopback, with a bearer token for a remote bind and 120 requests per minute. | 0.11 | 6 tests, live curl |
| Worktrees | `penelope work new/list/diff/apply/remove` keeps a task on its own branch; the live tree changes only on `apply`. | 0.12 | 1 test, live git worktree |
| Checkpoints and rewind | A checkpoint at every turn; `/rewind N` restores the transcript and the file changes of the last N turns. | 0.12 | 2 tests |
| Providers and models | `/providers` connects a provider; `/model` chooses the model of the current provider. Two separate screens, no mixed list. A pasted API key goes into the masked key field, never the prompt. | 0.12 | 3 tests, live screens and paste |
| Role models | `/model` → `r`: tool calls, processing, research/web search, coding, judge, router and filter, each with its own provider. | 0.12 | 1 test |
| Exact models and effort | `/model` asks the provider for its model list (cached under `.penelope/models/`), falls back to the built-in names, and shows the provider's own effort column. `e` cycles it; a model without the field shows `no effort` and gets no parameter. | 0.12 | 3 tests, live OpenCode list |
| Monthly budget | `/budget 20`, consumption and the rest of the month in the side panel and `/cost`. | 0.12 | 1 test |
| Sandbox and allowlist | `/sandbox on` runs shell commands through bubblewrap without network; a confirmed command is kept hashed for this project. | 0.12 | 2 tests, live bwrap |
| CI event stream | `penelope ask --json` writes newline-delimited events for CI and editors. | 0.12 | live Claude event stream |
| Search ops | `search probe [--daily]`, `search instances add URL`, health file and a systemd timer. `fanout` is on by default: every configured engine is asked in parallel, then the hits are deduplicated, scored and merged. `/search fanout on|off` switches it. | 0.12 | 1 test, live 3 engines |
| Eyes | With `screencodec-mcp` installed, pages and pictures arrive as text. | 0.1 | wired, no run in the harness |
| Auto-learning | After each answer the weaker model files lasting rules of the user at a waypoint. | 0.2 | 2 runs |
| Plugins | `penelope plugin add DIR` registers a plugin folder of Claude Code with its commands, skills and MCP servers. `/plugins` is a filterable screen; a command runs as `/plugin:command ARGS`. | 0.2 / 0.12 | 3 tests, live command turn |
| ZIP and server | `unzip` unpacks a ZIP inside the workspace after one question; `penelope serve` runs the local search, read, embed, rerank and redact API. | 0.11 | 3 tests, live ZIP, live HTTP API |
| Statistic | `penelope stats` counts the characters kept away from the main model and the masked items. | 0.2 | yes |
| Full screen interface | Transcript, input box, side panel with the painted picture, command list on `/`, palette on `ctrl+p`. | 0.3 | 12 turns |
| Approval | A command outside the safe list asks: run once, allow all in this session, or refuse. | 0.3 | 3 commands |
| Privacy filter | Known key formats, values behind names such as `password` or `token`, and private key blocks become `[masked:...]`. The level `pii` adds e-mail addresses and IBANs. | 0.4 | 5 turns |
| Text piece by piece | The answer appears while the model writes. | 0.4 | 15 words in 7 pieces |
| Sessions | Every conversation is stored with its transcript. The top row shows sessions as tabs. | 0.5 | 9 sessions |
| Unravel | `penelope memory unravel [N]` takes back the last N notes. | 0.5 | test only |
| Scout | A search task runs on the weaker model with 10 read-only tools. The main model gets a report of at most 15 lines. | 0.6 | 4 tasks |
| Web search | `web_search` ranks a server API, Startpage, DuckDuckGo, Bing, SearXNG, Brave, Tavily, Exa, Firecrawl and Wikipedia, with a cache and a score. | 0.6 / 0.11 | 9 tests, live 8 results |
| File tools | `tree`, `outline`, `read`, `find`, `grep`, `write`, `edit`. | 0.6 | 3 changes |
| Plan | The main model keeps the steps of a task. The side panel shows them. | 0.6 | 2 runs |
| Setup | `penelope setup` asks seven questions with numbered answers. | 0.6 | test only |
| Tool contract layer | One table in `spec.rs`; `route::dispatch` checks the role and every argument before a handler runs. A forged tool joins the same gate. | 0.11 | 4 tests, 3 live tool calls |
| Eight roles | lead, scout, worker, judge, tool, condenser, filter, router. `penelope provider use NAME --role ROLE` plugs a model into any of them. | 0.11 | `penelope route`, 1 live agent |
| Privacy model | `roles.filter` puts a model between the others. Strict JSON, fallback to the fixed rules, failures counted. | 0.11 | test against a stand-in server |
| Router model | `roles.router` chooses the plan. A broken plan falls back to the fixed plan; the limits of the user always win. | 0.11 | test against a stand-in server |
| Agents with `$` | Name, role, thinking, goal, limits, budget. The goal is not stored. The crew panel shows the names and models. | 0.11 | 1 live one-step agent, parser tests |
| Clusters | The orchestrator starts 1–4 clusters from parts. A profile names workers, an optional validator, slots (Telemach, Argos, Nostos), model or role per part, max parts and depth. Clusters can run in parallel and wait on each other with `after`; every part writes one `memory.md`; the validator can send the result back. `/cluster GOAL`, `/clusters`, `penelope cluster`. | 0.12 | 5 tests, live solo cluster with worker + validator |
| Crew panel | Lead, subagents by their names, plugged model and state. A Laertes family is gold and says "in training". | 0.11 | screen picture, 1 live run |
| Shared memory | `scope global` and a shared map for every project; consolidation keeps rules and complaints without a model call. | 0.11 | 2 tests |
| Brain and Obsidian | `/brain` draws the map; `penelope brain --write` makes a vault of Markdown files with `[[links]]`. | 0.11 | 1 test, screen picture |
| Cost in euro | `.penelope/usage.json` per role and model, prices in `config.json`, `penelope cost` and `/cost`. | 0.11 | 1 test, live rows |
| ScreenCodec and cursor | `screen` with the real tools and ids, `desktop`, `cursor` through hyprctl, xdotool, ydotool, the uinput helper, PowerShell or macOS Quartz. | 0.11 | 122 lines read, live desktop click 0→1→2, native pointer moved |
| Plugin MCP tools | `mcp_servers` and `mcp_call` behind the plugin allow gate, for HTTP models too. | 0.11 | 1 test |
| Plugin install and import | `/plugins install LINK` clones, unpacks or registers a plugin; the first start takes over the plugins of other harnesses. A ZIP is unpacked into the plugin home first. | 0.11 | 5 tests, live ZIP |
| Plugin administration | `plugin update NAME` clones the new commit of a git plugin into a quarantine folder, checks it there and switches the registry only after a clean check; a local/ZIP plugin is re-read. The registry pins every git plugin to its checked commit. `plugin remove NAME` takes it out of the registry and leaves the folder. | 0.11 | 3 tests, live update/remove |
| More tools | `session_search`, `http_request`, `json_query`, `git_diff`, `clipboard`, `agent`. | 0.11 | 1 test |
| Logo and keys | The woven mark above the wordmark, a short weaving animation on the home screen, F5 for a new session, F6 twice for delete, Delete in the session list. | 0.11 / 0.12 | TUI tests, tmux capture |
| Web search, ranked | 10 sources, cache, canonical URLs, diversity, scores, rate-limit fallback. A server search API and a reranker follow the same JSON contract. | 0.11 | 9 tests, live 8 results, live health rows |
| Scraper | HTML to Markdown: article, metadata, JSON-LD, lists, tables, code, boilerplate removed. | 0.11 | 6 tests |
| Research | several queries, the pages behind the hits, a cited report on the weak model. | 0.11 | 1 test, live cited report |
| Page warnings | The scraper flags instruction lines, zero-width/bidi text, CSS-hidden blocks, `hidden`/`aria-hidden` and fake system lines instead of obeying them. | 0.11 | 2 tests |
| PDF and reader API | `fetch` reads a PDF with the local `pdftotext`; a scan or a JavaScript page can fall back to one configured reader endpoint. A private target is refused before the request. | 0.11 | live PDF, 2 tests, live `/read` |
| Login and verification | `penelope login` signs in to Claude or stores an API key in the Secret Service (file fallback, mode 0600). `penelope auth` shows the state; `penelope auth verify` asks each provider for its model list. | 0.11 | live Claude verify, 1 fake-server test, 1 keyring test |
| Modes | `auto`, `manual`, `safe`, `review`, `privacy`, `power` as presets of delegate, run, edit, privacy and verify. | 0.11 | 1 test, sidebar row |
| Tool role and `computer` | A smaller model with ScreenCodec, cursor and MCP tools takes a whole computer task; its steps stay out of the lead's context. | 0.11 | 1 test, 1 live run |
| Skills Penelope writes | A successful turn with 5 or more tool calls writes a playbook under `.penelope/skills`; `skill_new` writes one on purpose. | 0.11 | 1 test, 1 live skill |
| Leak audit | `penelope audit` scans the settings folder and the endpoints; keys and plain http are reported, never printed. | 0.11 | 1 test, 0 findings live |
| Native pointer | `penelope input install` builds a `/dev/uinput` helper for Wayland; ScreenCodec uses it when ydotool is absent. | 0.11 | live desktop click 1→2 |
| Updater | `penelope update --check` and `update` read a signed manifest; no server yet. | 0.11 | 2 tests, blueprint |
| Lessons from tool calls | After a failed or refused call the weaker model files up to 3 lessons under the waypoint `tools`. | 0.7 | 4 lessons |
| Question to the user | `ask_user` opens a dialog with 2 to 6 answers. | 0.7 | 2 questions |
| Diff before a change | The question "Change this file?" shows the changed lines, at most 12 per side. Since 0.10 it leaves out equal lines between two changed places. | 0.9 | 3 changes |
| Filter for answers | Every finished text block of a model passes the privacy filter before screen and transcript. | 0.9 | 1 turn |
| Allow and deny for plugins | `penelope plugin allow NAME` puts the tools of a plugin's MCP servers on the allow list. A new plugin starts denied. | 0.9 | 1 turn |
| Undo | `undo` restores the file as it was before the last `write` or `edit`. The last 50 changes are kept. `penelope undo` and `/undo` do the same. | 0.10 | 1 turn |
| Edit with several places | One `edit` call replaces several pieces of one file. All happen or none, with one question and one diff. | 0.10 | 1 turn with 3 places |
| Grep with patterns | `grep` takes a regular expression with `regex: true`. Plain text stays the default. | 0.10 | 1 turn, 3 matching lines |
| Background jobs | `job_start`, `job_read` and `job_stop` run servers, watchers and long builds next to the conversation. How many run at once follows the hardware; the rest waits in a queue (`penelope limits`). When a command ends, everything it started ends. A command outside the safe list asks first. | 0.10 | 1 turn with 3 tool calls |
| Provider table | 23 entries at 0.10, 35 today. `penelope providers` and `penelope provider use`. | 0.10 | test only |
| Messages API | The kind `anthropic` talks to the Messages API with tool use. | 0.10 | test only |
| Eurykleia | `eurykleia.rs` checks every tool call against its schema before it runs, without a model. The third failed call of one tool in a turn closes that tool. Config `eurykleia`, default `on`. | after 0.12 | 309 calls of one SWE-bench run: 0 reports, while 20 of 28 tasks failed ([`CHECKER.md`](CHECKER.md)) |
| Executable checker | The checker runs the task's check command before the final answer, because the shape check does not see a wrong patch. | after 0.12 | SWE-bench runs ([`CHECKER.md`](CHECKER.md)) |
| Mitos | An MCP extension: a short tool index instead of the full tool list, full spec on demand. Every Mitos server stays a valid MCP server. `penelope mitos bridge` puts it in front of any MCP server. | after 0.12 | 1 live run, input tokens -51.9 % (see [Measured](RESEARCH.md)) |
| Factories, apps, mods | A factory runs a cluster profile on a cron schedule with an approval per run; an app is a small HTML page with data from `.penelope/`; a mod changes the interface and runs no code. | after 0.12 | checked by hand in a sandbox folder, 2026-11-30 |
| Workflows | A small script steers several agents; it runs in a sandbox without network or file access. | after 0.12 | tools `workflow_new`, `workflow_run` ([`WORKFLOWS.md`](WORKFLOWS.md)) |
| Eval and replay | `penelope eval` runs one task file under up to six setups and appends a table to `docs/RUNS.md`. `penelope replay` re-runs stored prompts. | 0.12 | the runs under [Measured](RESEARCH.md) |
| Sessions for HTTP endpoints | The messages of a conversation lie in `.penelope/sessions/ID.history.json`, so `penelope chat --resume N` goes on with it. | 0.10 | 1 resumed session against a stand-in script, no real provider |

The 73 tools: `run`, `run_detail`, `job_start`, `job_read`, `job_stop`,
`fetch`, `web_search`, `research`, `read`, `write`,
`edit`, `unzip`, `pr_create`, `undo`, `find`,
`grep`, `tree`, `outline`, `lsp`, `ask_user`,
`scout`, `scouts`, `plan`, `memory_go`, `memory_note`,
`memory_forget`, `memory_map`, `skill_new`, `skill`, `git_commit`,
`check`, `tool_new`, `plugin_new`, `mod_new`, `factory_new`, `app_new`, `tool_list`, `mcp_servers`, `mcp_call`,
`session_search`, `http_request`, `json_query`, `git_diff`, `clipboard`,
`agent`, `cluster_start`, `cluster_spawn`, `cluster_ask`, `cluster_status`,
`cluster_kill`, `cluster_dump`, `cluster_respawn`, `cluster_profile`, `computer`,
`screen`, `cursor`, `brief_check`, `brief_put`, `deep_research`, `memory_find`, `board_write`, `board_read`, `board_pin`, `board_resolve`, `attachment_read`, `tool_search`, `verify_fix`, `hand_off`, `mcp_install`, `plugin_install`, `session_message`, `workflow_new`, `workflow_run`.
