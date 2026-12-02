<p align="center"><img src="brand/lockup.png" alt="Penelope, the harness of Laertes" width="70%"></p>

<p align="center">
  <a href="cli/Cargo.toml"><img src="https://img.shields.io/badge/version-0.12.0-D2693F?style=flat-square&labelColor=181818" alt="version 0.12.0"></a>
  <a href="docs/PROVIDERS.md"><img src="https://img.shields.io/badge/providers-35-D2693F?style=flat-square&labelColor=181818" alt="35 providers"></a>
  <a href="docs/PARTS.md"><img src="https://img.shields.io/badge/MCP_tools-83-D2693F?style=flat-square&labelColor=181818" alt="83 MCP tools"></a>
  <a href="core/src/"><img src="https://img.shields.io/badge/tests-1340%2B_passing-6FA58C?style=flat-square&labelColor=181818" alt="1340+ tests passing"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Non--Commercial_(No_Derivatives)-D2693F?style=flat-square&labelColor=181818" alt="Non-Commercial Non-Derivative"></a>
</p>

# Penelope

Penelope is a modular AI agent harness for the terminal (and [Penelope Desktop](https://github.com/LaertesAI/Penelope-Desktop)), written in Rust. It sends searches and long tool output to a cheaper model, keeps notes in a causal memory graph, repairs malformed tool calls deterministically in `<50 µs`, and asks before every risky change. You choose the model for every role: the `claude` command with your own login, one of 35 providers, or a local specialist model like **Nostos 0.6B**.

<p align="center"><img src="docs/screens/home.png" alt="Start screen of penelope in kitty with the painted picture of Penelope at the loom and the input box" width="80%"></p>

## Modular Architecture (`v0.12`)

<p align="center"><img src="docs/architecture.svg" alt="Penelope Core v0.12 Modular Agent Harness Architecture" width="95%"></p>

## Install

No packaged release exists yet. Build from source on Linux with a Rust toolchain (edition 2021) and one model source: the `claude` command, an API key in an environment variable, or a local model server.

```bash
git clone https://github.com/LaertesAI/Penelope
cd Penelope
cargo build --release -p penelope-cli
./target/release/penelope doctor    # one line per program and setting Penelope depends on
```

`cargo test --workspace` runs the tests. No test needs a key or a model call. CI runs tests and clippy on Linux, Windows and macOS. The Windows and macOS branches were never run by hand.

## First start

```bash
penelope setup --here    # makes .penelope/ in this folder and asks seven questions
penelope                 # opens the full screen interface
penelope ask "Run the tests and tell me what fails"
penelope provider use groq    # pick another provider, see docs/PROVIDERS.md
```

<p align="center"><img src="docs/screens/chat.png" alt="penelope in kitty: transcript on the left, the painted picture and the session numbers on the right" width="100%"></p>

The screens above are pictures of kitty on a virtual display from version 0.10.0. The chat screen shows the stored transcript of the run of 2026-11-24.

## Penelope Desktop

A graphical window on the same core is in development. It has no release and is not part of this repository. See [`docs/DESKTOP.md`](docs/DESKTOP.md).

<p align="center"><img src="docs/screens/desktop-code.png" alt="Penelope Desktop, Code mode, empty start screen with a project folder demo and three suggestions; the UI is German" width="80%"></p>

## At a glance

| | |
|---|---|
| Version | 0.12.0, set in [`cli/Cargo.toml`](cli/Cargo.toml) and [`core/Cargo.toml`](core/Cargo.toml) |
| Stage | alpha: one developer, one PC. `main` holds work after the 0.12.0 tag, listed in [`DEVLOG.md`](docs/DEVLOG.md). |
| Licence | Source-Available, Non-Commercial, Non-Derivative (free download), see [`LICENSE`](LICENSE) |
| Providers | 35 entries and 32 catalog models, generated from the code: [`docs/PROVIDERS.md`](docs/PROVIDERS.md) |
| Tools | 73 MCP tools, see [`docs/PARTS.md`](docs/PARTS.md) |
| Platform | Linux. Background jobs read `/proc`. |
| Settings folder | `.penelope/` in the project, else `~/.penelope/` |
| Measured | one run per arm so far, failures included: [`docs/RESEARCH.md`](docs/RESEARCH.md) |

## Hosted factories

`penelope factory new NAME --cloud --every 3h --goal "..."` creates a factory on a Laertes server through your account
instead of a local timer. `penelope cloud login|status|plans|factories` and `penelope cloud factory stop|start|rm NAME`
manage them; the key is read from stdin and saved with mode 0600. On the server, `penelope cloud agent` turns the wishes
of the backend into local factories. Payment and the real hoster are not built yet. See [`docs/CLOUD.md`](docs/CLOUD.md).

## Documentation

| Page | What it covers |
|---|---|
| [`docs/PROVIDERS.md`](docs/PROVIDERS.md) | the 35 providers and 32 catalog models, how each connects, generated from `core/src/providers.rs` |
| [`docs/MODES.md`](docs/MODES.md) | work modes, policy presets, access levels, approvals and run policy |
| [`docs/PERMISSIONS.md`](docs/PERMISSIONS.md) | allow, ask or deny per group of tools |
| [`docs/MEMORY-GRAPH.md`](docs/MEMORY-GRAPH.md) | the memory map, notes, the knowledge graph and the Obsidian export |
| [`docs/CLUSTERS.md`](docs/CLUSTERS.md) | orchestrator, profiles, cascade, factories, apps and mods at a glance |
| [`docs/MITOS.md`](docs/MITOS.md) | the MCP extension with a tool index and attachments |
| [`docs/CLI.md`](docs/CLI.md) | every command and flag, the keys and slash commands |
| [`docs/DESKTOP.md`](docs/DESKTOP.md) | the desktop window, in development |
| [`docs/CLOUD.md`](docs/CLOUD.md) | hosted factories through a Laertes account and the server agent |
| [`docs/RESEARCH.md`](docs/RESEARCH.md) | measured results with dates, and the runs that failed |
| [`docs/SETTINGS.md`](docs/SETTINGS.md) | every key of `config.json` |
| [`docs/PARTS.md`](docs/PARTS.md) | every part with its version and real use, and the 83 tools |
| [`docs/AGENTS.md`](docs/AGENTS.md) | agents written with `$name(...)` and the eight model families |
| [`docs/SEARCH.md`](docs/SEARCH.md) | web search engines, ranking, the scraper and research |
| [`docs/SERVER.md`](docs/SERVER.md) | the local HTTP API: search, read, embed, rerank, redact |
| [`docs/ROADMAP.md`](docs/ROADMAP.md) | what is built, what is next, the known limits |
| [`docs/MITOS-BRIDGE.md`](docs/MITOS-BRIDGE.md) | Mitos in front of any MCP server |
| [`docs/MCP-SERVERS.md`](docs/MCP-SERVERS.md) | the MCP servers Penelope offers |
| [`docs/TOOL-SCAN.md`](docs/TOOL-SCAN.md) | the scan of tool descriptions for hidden orders |
| [`docs/KERKIS-GATES.md`](docs/KERKIS-GATES.md) | gates that stop outside text from starting risky calls |
| [`docs/WHITEBOARD.md`](docs/WHITEBOARD.md) | short-term memory shared by the parts of a project |
| [`docs/MEMORY.md`](docs/MEMORY.md) | memory speed and quality on synthetic stores |
| [`docs/ROUTING.md`](docs/ROUTING.md) | the cost mode with automatic escalation |
| [`docs/CHECKER.md`](docs/CHECKER.md) | the executable checker for code tasks |
| [`docs/CALIBRATION.md`](docs/CALIBRATION.md) | self-calibration per model |
| [`docs/EVAL.md`](docs/EVAL.md) | `penelope eval` and `penelope replay` |
| [`docs/RUNS.md`](docs/RUNS.md) | every real run with its numbers |
| [`docs/PRIVACY-FACTORY.md`](docs/PRIVACY-FACTORY.md) | the privacy filter measured on synthetic documents |
| [`docs/DEEP-RESEARCH.md`](docs/DEEP-RESEARCH.md) | the multi-round research method |
| [`docs/WORKFLOWS.md`](docs/WORKFLOWS.md) | scripts that steer several agents |
| [`docs/MODS.md`](docs/MODS.md) | mods: theme, labels, panels |
| [`docs/INBOX.md`](docs/INBOX.md) | inbox, messages and notifications |
| [`docs/SESSIONS.md`](docs/SESSIONS.md) | stored sessions |
| [`docs/QUESTIONS.md`](docs/QUESTIONS.md) | questions to the user before Penelope guesses |
| [`docs/CONTROL.md`](docs/CONTROL.md) | controls and displays |
| [`docs/CLAUDE-BACKEND.md`](docs/CLAUDE-BACKEND.md) | how Penelope drives the `claude` command |
| [`docs/WORKSPACE.md`](docs/WORKSPACE.md) | the workspace: `core/` and `cli/` |
| [`docs/AUTOUPDATE.md`](docs/AUTOUPDATE.md) | the updater blueprint |
| [`docs/SERVER-APIS.md`](docs/SERVER-APIS.md) | the server-side APIs behind search and reading |
| [`docs/DESIGN.md`](docs/DESIGN.md) | draft of the Design feature |
| [`docs/CLUSTER-IDEAS.md`](docs/CLUSTER-IDEAS.md) | building blocks for the cluster layer |
| [`docs/FEATURES-BUGS.md`](docs/FEATURES-BUGS.md) | features, bugs and open goals |
| [`docs/PLAN.md`](docs/PLAN.md), [`docs/PLAN-0.12.md`](docs/PLAN-0.12.md), [`docs/PLAN-0.13.md`](docs/PLAN-0.13.md), [`docs/PLAN-DEEPSEEK.md`](docs/PLAN-DEEPSEEK.md), [`docs/NEXT.md`](docs/NEXT.md) | plans, in order of age |
| [`docs/DEVLOG.md`](docs/DEVLOG.md), [`docs/Penelope 0.11.0 Devlog.pdf`](docs/Penelope%200.11.0%20Devlog.pdf) | the devlog of 0.11.0 and what came after |

Pictures: [`docs/screens/`](docs/screens) holds the screens, [`docs/charts/`](docs/charts) the two charts of the measurements. [`brand/`](brand) holds the mark and the lockup, see [`BRAND.md`](brand/BRAND.md). The workspace has the library [`core/`](core), the command [`cli/`](cli) and two sample apps in [`apps/`](apps).

## Licence and name

Laertes Source-Available Non-Commercial Non-Derivative License 1.0 (free to download and run for personal/research use; no modifications, derivative works, or commercial use), see [`LICENSE`](LICENSE). In the Odyssey Penelope weaves a shroud for Laertes and undoes part of it every night. `penelope memory unravel` takes notes back the same way. Versions before 0.5.0 were called Kate (`katecli`) and Strix Forgery (`strix`).
