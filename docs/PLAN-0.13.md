# Plan 0.13 — Workflows, Parity and Reliability

State: 2026-12-01, after the full Harness + CLI/TUI audit on Windows and Linux.
This plan builds on [`PLAN-0.12.md`](PLAN-0.12.md) and [`FEATURES-BUGS.md`](FEATURES-BUGS.md). It records the audit fixes
already landed in `0.12.1`, defines six concrete workflow improvements (*Abläufe*) where Penelope's parts still feel
disconnected, and sequences the work into `0.13.0`, `0.14.0` and `1.0`.

## 1. Audit fixes landed (0.12.1)

| Area | Fix | Files |
|---|---|---|
| Forged tools on HTTP models | `turn_api` now loads `mcp::tool_specs_for(ctx, "lead")` and dispatches forged tools via `forge::schema`, so `tool_new` works on OpenAI/Anthropic endpoints too (and denied tools stay out of the schema). | `core/src/backend.rs` |
| Windows shell quoting in `forge` | `forge::quote` now quotes with double quotes and escaped `"`/`%` on Windows `cmd.exe` instead of Unix single quotes. | `core/src/forge.rs` |
| Approvals outside TUI | `tools::ask_person` now routes through `ask::` when `PENELOPE_ASK_DIR` (ACP/Zed/Neovim) or `PENELOPE_TERMINAL=1` (interactive plain CLI) is active; `permissions::gate` uses `ask::confirm_here`; `ask::tty_open` supports Windows `CONIN$`/`CONOUT$`. | `core/src/tools.rs`, `core/src/permissions.rs`, `core/src/ask.rs` |
| `--root` MCP sandbox | `PATH_TOOLS` and `outside_root_refusal` now also guard `run`, `job_start`, `git_commit` (`files`), `verify_fix` (`test`), `pr_*`, and `scout`/`scouts`. | `core/src/mcp.rs` |
| Windows path, job, PID and CRLF fixes | `files::resolve` expands `~\` and bare `~`; `jobs::start` runs through `platform::shell` and writes `exit` from the child shell; `platform::process_alive` matches exact CSV PIDs; `notes::parse` handles `\r\n` frontmatter; TUI `/copy` uses `platform::clipboard_program(true)`. | `core/src/files.rs`, `core/src/jobs.rs`, `core/src/platform.rs`, `core/src/notes.rs`, `cli/src/tui/mod.rs` |
| Config safety & tool polish | `providers::use_provider` saves via locked atomic `config::save_keys` (no `_`-prefixed runtime key leaks); `tools::git_commit` fixes empty-hash formatting; `python` and `git rev-parse`/`describe` added to `SAFE_SUB`; `workflows` falls back to `orch::extract_json` for fenced JSON; `search::parse_bing` hoists `Regex::new` out of its loop. | `core/src/providers.rs`, `core/src/tools.rs`, `core/src/workflows.rs`, `core/src/search.rs`, `core/src/graph.rs` |
| CLI & TUI parity | TUI `Msg::Done` no longer drops factory suggestions (`repeats::note`); `/new` and `open_session` preserve `chat.refine`; `Overlay::Brain` bounds `PageDown`; `Overlay::Models` accepts bracketed paste; `/tasks` and `/board` added to TUI; plain chat gains `/new`, `/clear`, `/compact`, `/undo`, `/diff`, `/mode`, `/tasks`, `/board`, `/sessions`, `/inbox`, `/doctor`; `consolidate` picks the most recently active session (`last`); `HELP` updated with all subcommands. | `cli/src/tui/mod.rs`, `cli/src/main.rs` |
| Hydrogen UX Overhaul (4.3 → 9.1 / 10) | Fixed `"not signed in".contains("signed in")` false positive (`auth.rs`, `doctor.rs`, `view.rs`); piped `claude` stderr (`claudecli.rs`, `backend.rs`); pre-flight missing API key check (`llm.rs`); `setup` filters uncallable `laertes`, prints 4-line summary, chains login, and pauses in TUI `/setup`; grouped `HELP` + `<cmd> --help` / `help <cmd>` + typo suggestions; Unix-clean `ask` stdout + `-q` + stderr tool progress; TUI `readiness_hint`, `[policy]` footer badge, adaptive `hints()`, zero-overlap 15/16-col command lists, case-insensitive Palette, `Ctrl+O` aligned on `/providers`, `Esc` back stack, colored error toasts, `/mode` access+permissions view; plain-chat `/plan`/`/mode`/`/auth`/`/login`/`/providers`/`/model` with persistent `mut ctx`; `/edit` transcript rebuild for `claude-cli`. | `core/src/{auth,doctor,llm,setup,claudecli,backend,sessions}.rs`, `cli/src/{main,tui/mod,tui/view}.rs` |

---

## 2. Better workflows (Abläufe) for Penelope

Penelope already has strong individual modules (83 built-in tools, clusters, durable tasks, whiteboard, checker, worktrees,
LSP, ACP, factories, plugins). The main friction today is **how those modules connect during a real task**.

### Ablauf 1 — Isolated Turn → Checker/Judge → Single Diff Approval (closes B01)

**Current friction:** In normal `code` mode, edits hit the live working tree one file at a time with repeated approval
prompts. Meanwhile `work new/diff/apply` and `verify_fix` exist separately and must be invoked manually.

**Target flow:**
1. Add `edit_policy: "worktree"` (or `--isolated` on `ask`/`chat` and `/mode isolated`).
2. On the first write/edit of a turn, Penelope automatically creates a turn worktree (`.penelope/worktrees/turn-<id>`),
   points `write`/`edit`/`run`/`verify_fix` at it, and lets the model iterate with `test_command` + `verify_fix` without
   interrupting the user on every intermediate edit.
3. When the model finishes, the `judge` role checks the full diff and test evidence.
4. The user sees **one** consolidated diff + judge verdict with `[a]pply to tree / [k]eep branch / [d]iscard`.

**Acceptance:** 10 coding tasks run with zero unapproved writes to the live tree; a failed judge leaves the worktree for
inspection; `apply` merges cleanly or reports conflicts without touching dirty files.

### Ablauf 2 — Unified Orchestration Surface (`task` + `cluster` + `workflow` + `board`)

**Current friction:** Five orchestration primitives (`$agent`, `cluster`, `workflow`, `task`, `board`) exist with separate
CLI namespaces and no unified live TUI view. Monitoring or steering a running cluster requires switching back to CLI
subcommands (`cluster tail`, `cluster steer`, `cluster handoffs`).

**Target flow:**
1. Make **Tasks** (`penelope task` / `/tasks`) the durable front door for multi-step work, **Clusters** the parallel
   execution engine, **Workflows** the deterministic scripted pipelines, and **Board** their shared scratchpad.
2. Add a live **Orchestration Overlay (`F8` / `/runs`)** in the TUI:
   - Lists active & recent clusters, task cards, workflows and factories with status, phase, cost and elapsed time.
   - `Enter` tails live events/logs, `s` sends a steer note, `y`/`n` approves pending gates, `x` stops/kills.
3. Retire or route legacy `$agent(...)` steps through the same parallel DAG scheduler (`max_parallel` + `depends_on`,
   closing B11) instead of running steps sequentially.
4. **Effort policy for subagents:** Default research/scout/lookup subagents to **low** effort (`effort: "low"`), and
   coding/worker subagents to **medium** or **high** effort depending on task complexity.

**Acceptance:** Start a 2-worker + validator cluster from TUI, watch live part transitions in `F8`, steer one part, and
inspect its handoff without leaving the TUI.

### Ablauf 3 — Single Approval & Ask Protocol Across All Frontends

**Current friction:** `PENELOPE_APPROVE_DIR` (`.req`/`.ans`) and `PENELOPE_ASK_DIR` (`ask::Dialog`) are two separate
IPC protocols. TUI listens to both; ACP and plain CLI only speak `ask::`.

**Target flow:**
1. Add an optional `diff: Option<String>` and `cwd: Option<String>` field to `ask::Question` and route all approvals
   (`write`, `edit`, `run`, `git_commit`, `pr_create`, `pr_merge`, `unzip`, `permissions::gate`) through `ask::`.
2. Every frontend (TUI, plain CLI, ACP, Desktop) renders the same `Once / Session / Always / Deny` choices and writes to
   one approval audit log (`.penelope/approvals.jsonl`).

**Acceptance:** Same approval flow tested in TUI, `penelope chat --plain`, and `penelope acp` with one shared helper.

### Ablauf 4 — Model Failover & Context-Budget Preflight (closes B12)

**Current friction:** A 429 rate limit or 503 outage on the main provider stalls the turn after retries. Large turns can
still hit provider context limits before compaction triggers.

**Target flow:**
1. Support `main.fallbacks: [{ kind, base_url, model, api_key_env }]` (and per-role fallbacks) in `config.json`.
2. On retriable provider failure (429, 502, 503, 529, connection timeout) after backoff, automatically fail over to the
   next fallback for the turn, emit `Event::Note` showing the fallback model, and record a short cooldown.
3. Run a pre-turn token budget preflight (system prompt + project instructions + tool schemas + history) so compaction or
   tool-result clipping happens *before* the HTTP request fails with 400 context-length exceeded.

**Acceptance:** Fake-server test: primary returns 503 → turn completes transparently on fallback with correct euro cost;
oversized history compacts before first request.

### Ablauf 5 — Codebase Intelligence: Tree-sitter Repo Map & Multi-Language LSP (closes B23)

**Current friction:** `outline` is regex-based and `lsp` only launches `rust-analyzer`. On TypeScript, Python or Go repos,
the model spends extra turns grepping for symbols.

**Target flow:**
1. Add an incremental, mtime-cached symbol index (tree-sitter grammars for Rust, TypeScript/JS, Python, Go) stored under
   `.penelope/index/symbols.json`.
2. Expose a compact `repo_map` tool (and optional 1–2 KB auto-summary in `code` mode) ranked by import/reference graph.
3. Generalize `core/src/lsp.rs` to a configurable server map (`rust-analyzer`, `typescript-language-server`, `pyright`,
   `gopls`) selected by file extension.

**Acceptance:** `outline` and `repo_map` return accurate definitions on Rust, TS, Python and Go fixtures; `lsp` starts the
right server by extension with graceful fallback when the binary is absent.

### Ablauf 6 — CLI Ergonomics, Single Command Registry & Release Pipeline (closes B07, B15, B16, B19, B30)

**Target flow:**
1. **Single command registry:** Derive `HELP`, `penelope completions bash|zsh|fish|powershell`, and `docs/CLI.md` drift
   tests from one structured command table so documentation never falls behind.
2. **`penelope mcp add` full options:** Add `--url URL`, `--env KEY=VALUE`, and `--cwd DIR` (closing B19).
3. **`penelope auth verify --all`:** Also check configured search (`BRAVE_API_KEY`, `TAVILY_API_KEY`, etc.) and reader
   keys (closing B16).
4. **Plugin lifecycle polish:** Run `plugin install`/`update` on a background thread in the TUI with progress (closing
   B07), and add `penelope plugin remove NAME --delete` (closing B15).
5. **PR flow:** Add `pr_create --push` with its own explicit push confirmation (closing B30).
6. **Signed releases:** GitHub Actions release workflow building Linux, Windows and macOS binaries + SHA-256 checksums +
   Ed25519 signatures for `penelope update`.

---

## 3. Milestone sequence

| Release | Focus | Concrete deliverables |
|---|---|---|
| **0.12.1** | Audit & Windows parity *(landed)* | Forged tools in HTTP turns, Windows `forge::quote`/`resolve`/`jobs`/`process_alive`/CRLF notes, unified `ask` fallback for ACP & plain CLI, `--root` sandbox completion, TUI `/tasks` & `/board`, plain-chat slash parity, full Windows test suite green. |
| **0.13.0** | Core workflows & resilience | Ablauf 1 (`edit_policy: "worktree"` + judge gate), Ablauf 3 (single `ask::` approval protocol), Ablauf 4 (`fallbacks` failover + context preflight), Ablauf 6 (`mcp add` flags, `auth verify --all`, non-blocking `plugin install`, shell completions). |
| **0.14.0** | Live orchestration & code intelligence | Ablauf 2 (TUI `F8` live orchestration overlay + parallel DAG for `$agent`), Ablauf 5 (tree-sitter `repo_map` + multi-language LSP), first 20-task real eval table in `docs/RUNS.md`. |
| **1.0.0** | Production distribution | Signed cross-platform release binaries (Linux/Windows/macOS) + update server, TLS/multi-user auth for `penelope serve`, semantic local embeddings/rerank, Laertes provider live endpoints. |
