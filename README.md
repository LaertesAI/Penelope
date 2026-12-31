<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="brand/lockup-dark.png">
    <img src="brand/lockup.png" alt="Penelope, the harness of Laertes" width="68%">
  </picture>
</p>

# Penelope

Penelope is an agent for your terminal, written in Rust. You type a task, a language model of your choice plans and writes, and Penelope does the work around it: it runs the tools, repairs broken calls, asks you before something changes, masks secrets, shortens long outputs with rules and a cheaper model, and remembers what went wrong last time.

It works with your `claude` login, with an API key, or with a model on your own computer (Ollama, LM Studio, llama.cpp, vLLM).

**State:** version 0.13.5, an alpha before its first release. You can read and build everything here. The program itself needs a Laertes account and stays locked until the release, see [Account](#account). It is free for personal use, teaching and non-commercial research, see [Licence](#licence).

<p align="center"><img src="docs/screens/home.png" alt="The start screen of Penelope: a painting of Penelope at her loom, an input box, below it the mode, the model and the version 0.13.5" width="82%"></p>

## Measured against Claude Code

Both got the same tasks with hidden checks, three rounds each. Euros are computed for one round with one formula for both sides, from the tokens and the list prices.

| Tasks | Claude Code | Penelope | Difference in cost |
|---|---|---|---|
| 10 hard tasks, Sonnet on both sides, [17 December 2026](docs/bench/2026-12-17-claude-vs-penelope.jsonl) | 28 of 30 solved<br>0.770 € | 30 of 30 solved<br>0.298 € | −61 % |
| 15 tasks from SWE-bench Lite, Sonnet on both sides, [17 December 2026](docs/bench/2026-12-17-swebench-lite-claude-vs-penelope.jsonl) | 41 of 45 solved<br>1.878 € | 41 of 45 solved<br>1.270 € | −32 % |
| 8 small programs from nothing, in Penelope Haiku works and Sonnet checks, Claude Code [17 December](docs/bench/2026-12-18-newbuild-twp-haiku-sonnet.jsonl), Penelope [18 December 2026](docs/bench/2026-12-18-newbuild-twp9.jsonl) | 23 of 24 solved<br>1.631 € | 23 of 24 solved<br>0.425 € | −74 % |

- The sets are small. One or two solved tasks more or less prove nothing.
- Penelope needed 18 % more time on the 10 hard tasks and wrote 30 % more output.
- The setup of the last row was changed after a review and has not been measured again.

[`docs/RESEARCH.md`](docs/RESEARCH.md) holds every run with its method, including the ideas that lost.

## What happens with one tool call

<p align="center"><img src="docs/architecture.svg" alt="The path of one tool call: the main model writes it, Penelope repairs it, asks the person, runs it, masks secrets and shortens a long output, then the short text goes back to the model" width="100%"></p>

- **Repair.** A number in quotes or `file_path` in place of `path` is fixed in Rust. The model is not asked a second time.
- **Question.** Each group of tools (web, shell, write, computer and more) stands on allow, ask or deny. In a git repository the mode `code` works in a worktree of its own and asks once before the change reaches your files. With `"ask"` under `modes.code.edit_policy` it asks before every change:

<p align="center"><img src="docs/screens/approve-file.png" alt="Question before a change: line 4 of src/main.rs, the port 8080 becomes 9090, with the keys y to change it, a to allow all in this session and n to refuse" width="66%"></p>

- **Filter.** Keys, tokens and passwords in known formats become `[masked:…]` before a model reads the text. A secret without a known format passes. The level `pii` adds names, addresses, phone numbers, e-mail addresses, IBANs, tax ids and birth dates.
- **Shorten.** A long command output is cut before the main model reads it. Fixed rules handle known formats of builds and tests. The cheaper model turns the rest into 12 lines at most.

## Local specialist models (Apache 2.0)

Ready-to-run local weights (GGUF for Ollama / LM Studio / llama.cpp, MLX for Apple Silicon, plus an in-browser WebAssembly demo) are published at [huggingface.co/LaertesAI](https://huggingface.co/LaertesAI):

- **Nostos 0.6B** (tool calls & abstention, ~610 MB): `ollama run hf.co/LaertesAI/Nostos-0.6B-GGUF:Q8_0` · [Live Browser Demo](https://huggingface.co/spaces/LaertesAI/Nostos-0.6B-Tool-Calling-Demo)
- **Telemach 1.5B** (fast local code worker, ~1.5 GB): `ollama run hf.co/LaertesAI/Telemach-1.5B-GGUF:Q8_0`
- **Telemach 7B** (single-GPU local coder, ~4.4 GB): `ollama run hf.co/LaertesAI/Telemach-7B-GGUF:Q4_K_M`

## Install

You need a stable [Rust](https://rustup.rs) and one source of a model.

```sh
git clone https://github.com/LaertesAI/Penelope.git
cd Penelope
cargo build --release -p penelope-cli
./target/release/penelope doctor     # says what is missing
```

Copy `target/release/penelope` into a folder of your `PATH`. Of the commands below only `penelope login` works before the release:

```sh
penelope login laertes               # sign in, --device for a computer without a browser
penelope setup --here                # seven questions: models, search, privacy, policies
penelope                             # the full screen interface
penelope ask "Run the tests and tell me what fails"
```

To use another model:

```sh
penelope providers                   # 37 entries, and which ones have a key
penelope login openrouter            # stores the key
penelope provider use ollama --role weak --model hf.co/LaertesAI/Nostos-0.6B-GGUF:Q8_0
penelope provider use ollama --role worker --model hf.co/LaertesAI/Telemach-1.5B-GGUF:Q8_0
```

Linux is the system in daily use. The tests also run on macOS and Windows with every pull request. Background jobs need `/proc` and therefore Linux.

### Account

Penelope runs with a signed-in Laertes account. The account server keeps it locked until the first release, and every start asks again until then. After the release Penelope also starts offline. Until then `login`, `logout`, `auth`, `doctor`, `update` and `help` work, the other commands of this page do not. [`docs/CLOUD.md`](docs/CLOUD.md) has the details.

## What else is inside

| Part | What it does | More |
|---|---|---|
| Memory map | Notes lie at waypoints such as `java/api`. A failed call can leave a lesson, `penelope memory unravel` takes the newest notes back. | [MEMORY-GRAPH](docs/MEMORY-GRAPH.md) |
| Clusters, workflows, factories | An orchestrator splits a goal among several workers. A factory repeats that on a schedule. | [CLUSTERS](docs/CLUSTERS.md), [WORKFLOWS](docs/WORKFLOWS.md) |
| Agents, teams, bots | Agents keep their own role and memory, teams share a chat. A bot answers in Telegram or Slack. | [AGENTS](docs/AGENTS.md), [TEAMS](docs/TEAMS.md), [BOTS](docs/BOTS.md) |
| Search | Several engines are asked side by side, the ranking runs on your computer. | [SEARCH](docs/SEARCH.md), [DEEP-RESEARCH](docs/DEEP-RESEARCH.md) |
| MCP server | `penelope mcp` offers 98 tools to any MCP client. | [MCP-SERVERS](docs/MCP-SERVERS.md), [PARTS](docs/PARTS.md) |
| Cost | Tokens and euros per role and model, with a budget per month. | [ROUTING](docs/ROUTING.md), [SETTINGS](docs/SETTINGS.md) |

## What leaves your computer

- Your request and what the tools return go to the provider you chose, after the filter.
- The account server learns that your account starts Penelope.
- Search terms go to the engines you allow.
- Error reports go to Laertes only after you said yes. They hold no prompt and no file content. `PENELOPE_REPORTS=0` switches them off for good.
- None of this trains a model of Laertes. The data co-op (`penelope coop`) is meant to sell datasets of cleaned texts. It is off by default and collects nothing yet.

## Known limits

- Live runs went through the `claude` command and OpenCode Go. The other providers were tested against a stand-in server only.
- The privacy filter works with fixed rules, so it misses what has no known form.
- `undo` cannot take back what a shell command changed.

[`docs/ROADMAP.md`](docs/ROADMAP.md) has the full list, [`docs/NEXT.md`](docs/NEXT.md) says what comes next. A graphical version, [Penelope Desktop](docs/DESKTOP.md), uses the same core. It is locked until the first release as well.

## Documents

<details>
<summary>Use</summary>

| Document | Covers |
|---|---|
| [CLI](docs/CLI.md) | commands, flags, keys and slash commands |
| [SETTINGS](docs/SETTINGS.md) | the keys of `config.json` |
| [PROVIDERS](docs/PROVIDERS.md) | the table of providers and models |
| [CLAUDE-BACKEND](docs/CLAUDE-BACKEND.md) | how Penelope drives the `claude` command with your login |
| [MODES](docs/MODES.md) | the work modes `chat`, `work`, `agents` and `code` |
| [PERMISSIONS](docs/PERMISSIONS.md) | allow, ask or deny per group of tools |
| [SESSIONS](docs/SESSIONS.md), [TASKS](docs/TASKS.md), [INBOX](docs/INBOX.md) | stored conversations, tasks across sessions, events |
| [QUESTIONS](docs/QUESTIONS.md) | when a model asks you before it guesses |
| [SKILLS](docs/SKILLS.md), [MODS](docs/MODS.md) | skills Penelope writes for a project, and mods |
| [CONTROL](docs/CONTROL.md) | what can be steered and where (German) |
| [AUTOUPDATE](docs/AUTOUPDATE.md) | the updater with checksum and signature. Its server is not running yet |

</details>

<details>
<summary>How it is built</summary>

| Document | Covers |
|---|---|
| [WORKSPACE](docs/WORKSPACE.md) | [`core/`](core) is the library, [`cli/`](cli) the terminal program |
| [PARTS](docs/PARTS.md) | the parts up to version 0.12.0 and their real use |
| [MITOS](docs/MITOS.md), [MITOS-BRIDGE](docs/MITOS-BRIDGE.md) | a tool index and attachments for MCP, also in front of other servers |
| [KERKIS-GATES](docs/KERKIS-GATES.md), [TOOL-SCAN](docs/TOOL-SCAN.md) | gates against orders hidden in foreign text and in tool descriptions |
| [MEMORY](docs/MEMORY.md), [WHITEBOARD](docs/WHITEBOARD.md) | speed and quality of the memory, shared notes of a project |
| [SERVER](docs/SERVER.md), [SERVER-APIS](docs/SERVER-APIS.md) | the local HTTP API for search, read, embed, rerank and redact |
| [CLOUD](docs/CLOUD.md), [deploy](deploy) | the account, the release lock and workers on a server |
| [agents](agents), [apps](apps) | ready agents and small sample apps |

</details>

<details>
<summary>Measurements</summary>

| Document | Covers |
|---|---|
| [RESEARCH](docs/RESEARCH.md) | results with date and method, from 11 December on in German |
| [bench](docs/bench) | the raw data of the comparisons above |
| [RUNS](docs/RUNS.md) | the ledger of all runs |
| [EVAL](docs/EVAL.md), [CHECKER](docs/CHECKER.md), [CALIBRATION](docs/CALIBRATION.md) | how to measure on your own computer |
| [PRIVACY-FACTORY](docs/PRIVACY-FACTORY.md) | the filter on synthetic documents |
| [RECORDER](docs/RECORDER.md) | a local record of every tool call for later analysis |

</details>

## Take part

A bug or an idea goes into an [issue](https://github.com/LaertesAI/Penelope/issues/new/choose). `penelope doctor` prints most of what it needs. A weakness goes to a [private report](https://github.com/LaertesAI/.github/blob/main/SECURITY.md). The tests need no key and no network: `cargo test --workspace` starts them. On 22 December 2026 the CI ran 2,402 on Linux.

## Licence

[Laertes Source-Available Non-Commercial Non-Derivative License 1.0](LICENSE). You may download, read, build and run Penelope for personal use, teaching, your own evaluation and non-commercial research. Changed versions, redistribution and commercial use need a written permission.

In the Odyssey Penelope weaves a shroud for Laertes by day and undoes part of it at night. Until version 0.3.0 the program was called Kate, in 0.4.0 Strix Forgery.
