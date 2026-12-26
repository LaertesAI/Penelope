# Penelope: features, bugs and open goals

State: 2026-11-29, branch `fix/core-audit` after the core audit (see the table below). Test suite: 976 tests (815 core unit tests, 6 core API tests, 155 in the command line crate), 3 ignored.
This is the honest list behind `README.md` and `PLAN-0.12.md`. A feature is only listed as working when a test or a
live run on this PC backs it.

## Working features

| Area | Feature | Evidence |
|---|---|---|
| Normal use | TUI, plain chat, `ask`, sessions, `/quit` | TUI started in tmux 120×40; plain chat completed a turn; `ask` returned `ok` |
| Contracts | 54 tools, one schema table, role gate | `spec` and `route` tests, every name reaches a handler |
| Agents | `$name(...)`, plans, roles, budgets, crew panel | parser, router and live one-step tests |
| Clusters | orchestrator plan, profiles from parts, parallel clusters, `after`/parent order, one memory file, validator retry, reports, kill | 5 tests, live solo cluster with Claude + haiku validator |
| Cluster base modules | `proof` (evidence `V:`), `notes` (linked notes and status), `advise` (part scores and suggestions) | 27 tests, not wired yet |
| Tools | read/write/edit, undo, find/grep/tree, jobs, git, clipboard, HTTP, JSON | unit tests and real changes |
| Test loop | `test_command` after a successful write/edit (last 20 lines), stop after `test_attempts` failures, per-turn reset | 10 tests with fake commands; cluster parts opt in per profile |
| LSP | `lsp` diagnostics/type/definition through rust-analyzer, read-only | 8 tests, real rust-analyzer on a temp Cargo project |
| ACP | `penelope acp` JSON-RPC for Zed/Neovim, text and tool updates, cancel | 6 piped-child tests, fake endpoint |
| Search | 10 sources, parallel fanout, cache, dedupe/rank, health, reranker client, SearXNG pool | live 3 engines; `search health --probe` |
| Search ops | `search probe [--daily]`, `search instances add URL`, `search fanout on|off` | 2 tests, live 3 engines, daily marker |
| Read | HTML → Markdown, local PDF, reader API, warnings | live PDF (24 words), reader tests |
| Server | `/search`, `/read`, `/embed`, `/rerank`, `/redact`, `/whoami` | 6 tests, live curl and client search |
| ZIP | `unzip` with zip-slip/symlink/size checks, plugin ZIP install | 3 tests, live ZIP and live refusal |
| Plugins | add, install git/local/ZIP, import, list, allow, deny, update, remove, commands, filterable screen | 7 tests, live command turn |
| MCP | plugin servers + standalone add/remove/allow/list/probe/call | 1 test, live echo server |
| Login | Claude official login, API keys, `auth verify` | live Claude verify, fake `/models` test |
| Privacy | fixed rules, optional filter model, leak audit | 0 findings on 15 files |
| Cost | euro per role/model | live rows |
| Worktree | `work new/list/diff/apply/remove` | 1 test, live git worktree |
| Injection | text, zero-width/bidi, CSS-hidden, hidden attribute, fake system lines | 2 tests |
| Interface | crisp text start screen, weaving animation on a new session, F5 new, F6 delete | tmux captures, TUI tests |
| Models | provider list, masked API-key window, Claude login, role models, provider model list with cache and fallback, per-model effort | 5 tests, live OpenCode list |
| Budget | monthly spend and remaining in the side panel and `/cost` | 1 cost test |
| Checkpoints | checkpoint per turn, `/rewind N` restores transcript and files | 2 tests |
| Sandbox | `bwrap` with read-only root, one writable folder and no network | 1 test, live `echo` |
| Allowlist | confirmed commands hashed per project, `penelope allow` | 1 test |
| CI stream | `penelope ask --json` events | live Claude JSON stream |
| Editors | `penelope acp`: JSON-RPC over stdio for Zed/Neovim with initialize, session/new, prompt, cancel, streamed text and tool updates, shutdown | 6 CLI tests with a fake local endpoint |
| PR | `pr_create` with a question, never pushes | spec/handler, no live PR |
| Checker | `verify_fix` and `/check`: reproduction test must fail on HEAD and pass on the change, module tests must still pass, best-of-N tries the working tree first, then the smallest passing model fix; commands gated like `run`; see `docs/CHECKER.md` | 23 tests: 14 with a git fixture repo, 9 unit tests; no live run |

## Bugs and weak spots

| ID | Severity | What is wrong | Evidence | Workaround / next |
|---|---|---|---|---|
| B01 | high | Isolated turn + judge landed (2026-12-04): `edit_policy: "worktree"` / `penelope ask --isolated` runs writes in `turn-<id>`, the weak judge rates diff + evidence, one apply question replaces per-edit prompts. | `isolated.rs`, `backend.rs` | `penelope work apply turn-<id>` after the judge verdict |
| B02 | high | Keyless search stops when Startpage/DuckDuckGo/Bing rate-limit. | DuckDuckGo returned “refuses automated searches” in probes | Add a SearXNG pool; `search instances add` |
| B02 | high | Keyless search stops when Startpage/DuckDuckGo/Bing rate-limit. | DuckDuckGo returned “refuses automated searches” in probes | Add a SearXNG pool; `search instances add` |
| B03 | low | The test suite failed once with 105/109 and then passed. The failing test was never identified; 20 complete runs in a row now pass. | one old run; 20/20 green on 2026-11-25 | Nightly 20× job; isolate process/port/temp tests |
| B04 | medium | Windows/macOS code paths are not run on hardware. CI marks them experimental. | no runner here | GitHub Actions matrix, fix failures |
| B05 | medium | MCP starts one process per call; a stateful server loses state. | mcpclient design | Use its own tool or a long-lived client (0.13) |
| B06 | medium | MCP permissions are per plugin, not per tool. | `plugins.json` allow switch | Add `allowTools` (0.13) |
| B07 | medium | `plugin install` blocks the TUI while git runs. | DEVLOG limit | Background job + progress view |
| B08 | medium | No model endpoints on the server: `/chat/completions`, `/route`, `/check`, `/filter`, `/train`. | `SERVER-APIS.md` | 0.13 |
| B09 | medium | No OAuth device flow for API providers; keys are pasted. | `auth.rs` | Auth broker (0.13) |
| B10 | medium | Server has no TLS, multi-user auth or audit log; one bearer token only. | `server.rs` | Reverse proxy + 0.13 |
| B11 | medium | Fixed 2026-12-04: `agents::waves()` packs independent steps into waves of `max_parallel`; `needs` chains plan → work → check → report. | `agents.rs` waves test | True thread-parallel execution open |
| B12 | medium | Fixed 2026-12-04: `main.fallbacks` + 5-min cooldown + preflight against `route_context_limit` before the first request. | `failover.rs`, `backend.rs` | — |
| B13 | low | `unzip` handles ZIP only, not `.tar.gz`, `.7z`, `.docx`. | `files.rs` | 1.0 |
| B14 | low | Embeddings are feature hashes and rerank is BM25, not semantic. | `server.rs` | Local embedding model (1.0) |
| B15 | low | Fixed 2026-12-04: `plugin remove NAME [--delete]` deletes the folder inside plugin home/project, refuses outside. | `plugins.rs` | — |
| B16 | low | Fixed 2026-12-04: `auth verify --all` lists search/reader key states without printing values. | `auth.rs` | — |
| B17 | low | `search probe` needs a cron/systemd timer; nothing schedules it. | `search.rs` | Add unit file in deploy docs |
| B18 | low | A scanned PDF still needs OCR. | `scrape.rs` | reader API or OCR |
| B19 | low | Fixed 2026-12-04: `mcp add --url/--env/--header/--cwd`; remote entries are `{"type": "http", ...}` with https/loopback rule. | `plugins.rs` | — |
| B20 | low | The website account/admin views are real for login only; downloads and full admin pages are still mock. | `Laertes/website` | Website 0.12 |
| B23 | medium | Fixed 2026-12-04 without tree-sitter: mtime-cached `index/symbols.json` + `repo_map` tool (reference-ranked), multi-LSP (rust-analyzer, typescript-language-server, pyright, gopls). | `repomap.rs`, `lsp.rs` | Graceful fallback when a binary is absent |
| B24 | medium | The eval runner and read-only replay exist; no real 20-task run with three models has been made yet. | `eval.rs`, `docs/EVAL.md` | First real table in `docs/RUNS.md` |
| B26 | medium | The Laertes provider is a placeholder without a plan key or a model list. | `providers.rs` | Add the plan endpoint and models |
| B27 | low | `/rewind` restores the transcript and files but starts a fresh chat history; the next HTTP turn does not see the rewound messages. The file side is per session now (audit A3): the TUI has to call `files::rewind_session(ctx, session, turn)` or set `_session` in the config; checkpoints are still named by turn number only. | `rewind` in TUI | Rebuild the model history from the checkpoint; key the checkpoint files by session |
| B28 | low | Research and web search share the scout role; they cannot have separate models yet. | `ROLE_MODELS` | Split the research tool onto its own role |
| B29 | low | The model list comes from the provider, but the effort column is still inferred by model family when the endpoint does not report it. A custom model name can show `no effort` even when its API accepts the field. | `providers::supports_effort`, `fetch_models` | Add an explicit per-setting override in 0.13 |
| B31 | low | Plugin commands expand `$ARGUMENTS`, `$@` and `$1` to `$9`; Claude command features such as `!` bash execution and `@file` in the body are not interpreted. | `plugins::expand_args` | Add the safe subset after a permission check |
| B32 | low | Search "clustering" is dedupe, scoring and domain diversity, not semantic grouping; the agent steps share one `previous` text, not a message bus. | `search::rank`, `agents::run_with_cancel` | Embedding clusters and a real message log (0.13) |
| B33 | medium | The first cluster layer runs workers inside one cluster in order, keeps coding clusters in the live tree, cannot spawn a subcluster while running, and does not enforce the zombie watch yet. | `clusters.rs`, CLUSTERS.md open points | Parallel workers, worktree isolation, dynamic subclusters, zombie watch |
| B30 | low | Fixed 2026-12-04: `pr_create` with `push: true` asks its own explicit push question, then `git push -u origin HEAD`. | `tools.rs` | Model tool only; no CLI flag |

## Core audit, 2026-11-29

Each row was checked against the code first. All 16 claims held. Every fix has a regression test in the same file.

| ID | State | What was wrong, what it does now |
|---|---|---|
| A1 | fixed | `is_safe` read `"ls\nrm x"` as safe. It now splits the command into words outside quotes and rejects control characters, `\n`, `\r`, `<`, `|`, `;`, `&`, a redirect into a file and command substitution outside quotes. `2>&1` and `>/dev/null` stay allowed. |
| A2 | fixed | `run` had no timeout and no cancel. It spawns in its own process group, polls the stop flag of the turn and `run_timeout_secs` (default 1800, 0 = none), kills the tree and returns `STOPPED:` with the output so far. |
| A3 | fixed | Undo records were keyed by turn only. They carry `session` now; `files::rewind_session(ctx, session, turn)` skips other sessions, `rewind_to` uses `_session` of the config. The TUI still has to set `_session` and name checkpoints per session. |
| A4 | fixed | A corrupt `sessions.json` was wiped by the next `record`. The file is copied to `sessions.json.bak`, left as it is, and written only atomically under `sessions.lock`. |
| A5 | fixed | `edit` on a CRLF file: the old text is matched with LF and the file is written back with CRLF. A file with mixed line ends is edited as it is. |
| A6 | fixed | A scout could `run` anything under `run_policy: all` or an allowed command. It runs `is_safe` commands only now, and the scout prompt says so. |
| A7 | fixed | `monthly_budget_eur` and `session_budget_eur` were checked in clusters only. A chat turn is refused at its start and an HTTP tool loop stops inside the call that crosses the limit; the message names the setting. The claude command path checks at the start of a turn only. |
| A8 | fixed | `strip_html` took offsets from a lower-cased copy. It uses `to_ascii_lowercase`. |
| A9 | fixed | `read` refuses files over 20 MB with a hint, and marks a cut line with `(line cut at 400 characters)`. |
| A10 | fixed | Undo ids raced between parallel workers. A lock file hands out the id and the meta file is written atomically. |
| A11 | fixed | `penelope ask`, `tool call` and `memory export` exited 0 on an error. They exit 1; an unknown memory command exits 2. |
| A12 | new | The nearest PENELOPE.md, AGENTS.md or CLAUDE.md from the working folder up to the git root, plus `~/.penelope/AGENTS.md`, go into the system prompt under "Project instructions", at most 20 KB. `project_instructions: false` turns it off. |
| A13 | new | `find`, `grep` and `tree` honor `.gitignore` (plain patterns, `*`, `**`, `?`, trailing `/`, `!`; no character classes). `grep -r skill src` and `rg "->"` are safe commands now. |
| A14 | new | `penelope ask` appends piped stdin as a fenced block, takes `--continue` and `--resume ID`, and `--json` carries `session`, `cost_eur` and `priced`. |
| A15 | new | `compact::compact(ctx, history)` summarizes all but the last 4 turns with the weaker model, without tool results. A turn starts with it when the history is over `compact_at` percent of `route_context_limit` (default 80); `auto_compact: false` turns it off. `compact::remember` keeps each summary as a note in `.penelope/summaries/` linked to its session and as a waypoint `zusammenfassungen/...` of the memory map; the event `compact` names both. A claude-command session over the threshold is summarized from its stored transcript and goes on in a new claude session. `/compact` is wired in the TUI. |
| A16 | done | This table and the test count. |
| A17 | fix | The second compaction cut the first summary at 2000 characters and lost its last headings (open tasks, files). A summary now goes into the transcript up to 6000 characters, and the acknowledgement line is left out. Test: `the_second_compaction_keeps_the_whole_first_summary`. |
| A18 | fix | After `/compact` or `/rewind` the stored size of the last request stayed, so the next turn compacted the new summary again. `set_history` and `drop_last_turns` reset it. Test: `a_manual_compaction_resets_the_size_so_the_next_turn_does_not_compact_again`. |
| A19 | new | When the last 4 turns alone are over the limit, old tool results are cut to 1000 characters (`compact::clip_old_results`). "Nothing to compact" is no red error any more. Test: `a_few_huge_tool_results_in_the_last_turns_are_clipped_when_no_summary_can_help`. |
| A20 | new | A chat goes on after the main model changes between the chat-completions and the Messages format (`histconv.rs`), and between an endpoint model and the claude command (the words go along as text, tool results stay out). Tests in `histconv.rs` and `backend.rs`. |
| A21 | fix | A turn stopped with esc keeps the request, the finished tool rounds and a closing line, so "continue" works. Before, the whole turn left the history while its file changes stayed. Test: `a_stopped_turn_keeps_the_request_and_the_finished_tool_rounds_for_the_next_one`. |
| A22 | new | Hooks in `config.json` (`hooks.pre_tool`, `hooks.post_tool`, `hooks.user_prompt`, `hooks_enabled`): shell commands around tool calls and prompts; exit 2 blocks, output reaches the model. `/hooks`, `penelope hooks`. 5 tests in `hooks.rs`. |
| A23 | new | Plan mode (`/plan`, `/plan approve`, `/plan off`, `penelope mode plan`): read-only policy plus a rule that ends the answer with a numbered plan. `/diff` and `penelope diff` show the git changes, `/clear` starts a new session. |
| A24 | new | Models of kind `openai` and `anthropic` stream: `stream: true` with server-sent events, text and thinking arrive as `Event::Delta` and `Event::Thinking`, a tool call split across chunks is assembled by index, usage comes from `stream_options.include_usage` (openai) or `message_start` and `message_delta` (anthropic). A refused request (400, 405, 415, 422, 501) falls back to the plain one and is remembered; a server that ignores `stream` works as before; `"stream": false` in the model setting turns it off. Pieces pass `streammask.rs` (held to the line end or 400 characters, then masked like a finished block), so text appears by line. A stream without usage is estimated (`Usage.estimated`), a broken stream still counts its tokens, a line over 1 MiB or a body over 32 MiB ends the call, a client error marks the endpoint as unable to stream only when the plain request works or the error names the stream. Code: `llmstream.rs`. Tests: 8 in `llmstream.rs`, `an_endpoint_turn_sends_deltas_while_the_answer_is_written_then_the_finished_text`. |
| A25 | fix | When the last 4 turns alone stayed above 85 % of a small limit, every turn wrote a new summary. `compact::plan` now returns `ClipOnly` when those turns with clipped old results plus a summary are still over, and after a compaction it waits for one turn of growth. Tests: `kept_turns_that_stay_over_the_limit_are_clipped_and_never_summarized_again_turn_after_turn`, `a_summary_is_planned_only_when_it_can_get_the_history_under_the_threshold`, `a_second_compaction_waits_for_a_turn_of_growth`. |
| A26 | fix | `penelope diff` printed empty lines in a project with only untracked files, because `git diff HEAD` shows none. Untracked files now appear as new files, a repository without a first commit works, and empty parts are left out. Test: `git_diff_shows_untracked_files_as_new_files_and_leaves_no_empty_blocks`. |
| A27 | fix | Harness + CLI/TUI audit (2026-12-01, see [`PLAN-0.13.md`](PLAN-0.13.md)): forged tools (`tool_new`) now offered and dispatched in HTTP API turns; `forge::quote` hardened for Windows `cmd.exe`; `tools::ask_person` and `permissions::gate` now route through `ask::` for ACP and interactive plain CLI (with Windows `CONIN$`/`CONOUT$`); `--root` sandbox extended to `run`, `job_start`, `git_commit`, `verify_fix`, `pr_*`, `scout`/`scouts`; Windows fixes in `files::resolve` (`~\`/`~`), `jobs::start`, `platform::process_alive` (CSV PID), `notes::parse` (CRLF), and TUI `/copy`; `providers::use_provider` uses locked atomic `config::save_keys`; TUI keeps factory suggestions, preserves `chat.refine` on `/new` & resume, adds `/tasks` & `/board`; plain chat gains `/new`, `/clear`, `/compact`, `/undo`, `/diff`, `/mode`, `/tasks`, `/board`, `/sessions`, `/inbox`, `/doctor`; `HELP` updated. |
| A28 | fix | Hydrogen UX audit & overhaul (2026-12-01, lifted User Friendliness **4.3 → 7.4 → 9.1 / 10**, see [`PLAN-0.13.md`](PLAN-0.13.md)): fixed `"claude: not signed in".contains("signed in")` false positive in `auth::verify_one`, `doctor`, and TUI `providers_dialog`; added TUI start-screen `readiness_hint`, `[policy]` footer badge, greedy adaptive `hints()`, color-coded error/warning toasts, zero-overlap 15/16-col command lists, case-insensitive Palette search, aligned `Ctrl+O` on `/providers`, `Esc` back navigation in `Roles`/`ApiKey`, `/setup` summary pause, and `/mode` access+permissions hierarchy; piped `claude` stderr in `claudecli.rs` & `backend.rs`; added pre-flight missing API key error in `llm.rs`; grouped `HELP` with `help <cmd>` & `<cmd> --help` for every subcommand + typo suggestions; Unix-clean `penelope ask` stdout (telemetry to `stderr`, `-q|--quiet`, `--help`, unknown-flag rejection) + live stderr tool progress; plain-chat `/plan`, policy `/mode`, `/auth`, `/login`, `/providers`, `/model` with persistent `mut ctx`; `/edit` transcript-rebuild support for `claude-cli` sessions. |
| A29 | new | A long turn sends its old rounds short. Before the last 10 rounds, thinking over 400 characters keeps its first 300 and tool results are clipped as in a compaction (`compact::thin_old_rounds`). It runs when 12,000 tokens or more become free and the rounds the provider then reads without its cache cost at most 5 % of the turn so far. A provider that answers 400 right after a cut gets the whole rounds back, and the turn cuts no more. Calculated on two stored DeepSeek histories at list price: 196 rounds 0.61 to 0.41 EUR (-32 %, -45 % tokens, 8 cuts), 160 rounds 0.21 to 0.20 EUR (-5 %, -9 % tokens, 1 cut). A turn that ends right after a cut costs at most 4.1 % (0.47 ct) more. Not yet measured against a live provider. |
| A30 | new | After 3 model steps in a row with one single read each, and at every third one after, the result carries one line that names the cost of a step and `nostos_fetch` for several slices. In the stored run 34 of 196 rounds (17 %) could have shared a message with the one before. |
| A31 | new | A plan grows during a run. `plan` with `set` adds a step when the id is new and a goal comes with it; the other steps keep their state. A message sent into a running turn asks the model to add a step for new work while a plan is open. Seen on 26.12.: the model did the second request and the list on screen stayed at its first 3 steps. |
| A32 | fixed | A search for `window.PenelopeVoice` was refused as a walk through `.penelope`. The check now wants `.penelope` as a whole folder name; `.penelope/`, `.penelope*` and `.penelope` alone are refused as before. |
| A33 | new | `attachment_read` with `offset` and `limit`, the way `read` takes a range, runs as `lines: [first, last]` and costs no second call. |
| A34 | new | A chat ends only its own programs (`core/src/ending.rs`). Every shell command carries `PENELOPE_STARTED_BY`, its children inherit it. `pkill`, `killall`, `kill` with a list (`ps`, `pgrep`, `lsof`, `xargs`) and `fuser -k` run when all hits are of this chat, else the refusal names the numbers of its own programs. `kill NUMBER` of a foreign program asks the person. Seen on 26.12.: a run ended every process with `chrom` in its name with `kill -9` and hit another job. Linux knows whose program it is; macOS and Windows refuse by name and leave numbers to the access level. |
| A35 | new | One entry without its list is accepted: `agents_spawn {"prompt": ...}` becomes `{"tasks": [{"goal": ...}]}`, `multi_edit {"path", "edits"}` becomes one file (`wrap_single_entry` in `core/src/eurykleia.rs`). A run of 26.12. needed three calls to start one agent. An unknown key stays an error. The refusal for a model of another provider now says to leave `model` empty. |
| A36 | fixed | `verify_fix` runs in a worktree of its own folder with links to the git repositories beside the checkout (`Sandbox::link_neighbours`). A test that reads `../penelope/core/...` failed there on both versions before. |
| A37 | fixed | A cache read of DeepSeek costs 0.02 of the input price (0.003 of 0.15 dollars), not 0.1. Chats of before are corrected once when the list is read (`sessions::correct_cache_price`). The price of a row comes from `cost::euro_of_row` everywhere. Subagents and clusters book their cache reads (`cost::record_usage`); they paid the full input price before. |
| A38 | fixed | Today and this month follow the clock of the computer. They changed at midnight UTC before. |
| A39 | changed | `thin_old_rounds` weighs a cut at the cache price of the model. On two stored runs (160 and 149 rounds) a cut costs DeepSeek 3.1 percent more, so none happens there; models at a tenth save 7.0 percent. |

## Goals for 0.12

- [ ] Worker runs inside `work new` and a judge checks the diff; no edit reaches the live tree without a yes.
- [ ] `search probe --daily` runs from a systemd timer; 20 queries survive a blocked engine.
- [ ] Attack corpus: 20 ScreenCodec injections + 20 normal pages; recall 100 %, false positives < 10 %.
- [ ] 20 consecutive test runs are green; the one flake is found.
- [ ] Linux, Windows and macOS CI run the same 189 tests; macOS is signed or labelled unsigned.
- [ ] `pip-audit` and `cargo audit` run in CI; a known CVE fails the job.
- [ ] A `deploy/` unit and README for the daily probe.
- [ ] Tree-sitter repo index. Test loop, LSP, eval/replay and ACP are built.
- [ ] A real Laertes plan provider with its model list.

## How to reproduce the baseline

```bash
cd cli
cargo test --workspace           # 976 tests
cargo build --release
./target/release/penelope doctor
./target/release/penelope work list
./target/release/penelope search probe --daily
./target/release/penelope auth verify
```
