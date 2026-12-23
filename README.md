<p align="center"><img src="brand/lockup.png" alt="Penelope, the harness of Laertes" width="68%"></p>

<p align="center">
  <a href="cli/Cargo.toml"><img src="https://img.shields.io/badge/v0.12.0-alpha-D2693F?style=flat-square&labelColor=181818" alt="v0.12.0 alpha"></a>
  <a href="docs/PROVIDERS.md"><img src="https://img.shields.io/badge/providers-35-262626?style=flat-square&labelColor=181818" alt="35 providers"></a>
  <a href="docs/PARTS.md"><img src="https://img.shields.io/badge/MCP_tools-83-262626?style=flat-square&labelColor=181818" alt="83 MCP tools"></a>
  <a href="core/src/"><img src="https://img.shields.io/badge/tests-1340%2B_passing-6FA58C?style=flat-square&labelColor=181818" alt="1340+ tests passing"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Source--Available_(Non--Commercial)-D2693F?style=flat-square&labelColor=181818" alt="Source-Available Non-Commercial"></a>
</p>

# Penelope

**Build your AI out of parts — not one monolithic black box.**

Penelope is a local-first AI agent harness written in Rust, powering both the terminal TUI and [Penelope Desktop](https://github.com/LaertesAI/Penelope-Desktop). Instead of sending every file read, schema retry, and privacy check to a single expensive frontier model, Penelope splits the work across specialized roles: your `claude` CLI login, any of 35 API providers, or a local 0.6B specialist like **Nostos** trained with [Panto Engine](https://github.com/LaertesAI/Panto-Engine).

<p align="center"><img src="docs/screens/home.png" alt="Penelope start screen in kitty showing the painted Penelope artwork and prompt bar" width="82%"></p>

## Why Penelope

| Problem in typical harnesses | How Penelope handles it |
|---|---|
| **Wasted round-trips on trivial JSON typos** (`"42"` instead of `42`, `file_path` instead of `path`) | **Typestate-Eurykleia (`core/src/eurykleia.rs`):** deterministic `<50 µs` schema repair and protocol preconditions before the tool runs — zero extra LLM retries. |
| **Parallel agents clobbering each other's files** | **Mitos v2 + Ariadne-MVCC (`core/src/mitosbridge.rs`):** key-scoped optimistic concurrency so workers editing disjoint files never false-conflict. |
| **Leaking secrets & PII to cloud models** | **Local Privacy Filter (`core/src/privacy.rs`):** strips API keys, bearer tokens, DB-URI passwords, and PII locally before payloads leave the machine. |
| **Blind spending & runaway agent loops** | **Explicit approval gates**, causal memory graph (`penelope memory`), token/cost ledger, plus library-ready `cascade.rs`, `sisyphus.rs`, and `budget.rs` controllers. |

## Architecture (`v0.12`)

<p align="center"><img src="docs/architecture.svg" alt="Penelope Core v0.12 Modular Agent Harness Architecture" width="96%"></p>

## Quickstart (Build from Source)

> **Status:** Early alpha (`v0.12.0`). No prebuilt binaries yet. Linux is the primary tested platform (background jobs read `/proc`); Windows and macOS pass CI checks and clippy.

Requirements: Rust stable (edition 2021) and at least one model source (`claude` CLI, an API key in env, or a local server).

```bash
git clone https://github.com/LaertesAI/Penelope.git
cd Penelope
cargo build --release -p penelope-cli

# Verify local tools, environment, and configuration
./target/release/penelope doctor
```

Penelope needs a Laertes account, and the account server keeps it locked until the first release
([`docs/CLOUD.md`](docs/CLOUD.md)). First run inside a project directory:

```bash
penelope login laertes            # sign in; --device for a machine without a browser
penelope setup --here             # creates .penelope/ and asks 7 setup questions
penelope                          # opens the full-screen terminal UI
penelope ask "Run the tests and tell me what fails"
penelope provider use groq        # switch provider (see docs/PROVIDERS.md)
```

Run the offline test suite (zero API keys or network calls required):

```bash
cargo test --workspace
```

<p align="center"><img src="docs/screens/chat.png" alt="Penelope terminal chat view with transcript on the left and session metrics on the right" width="96%"></p>

## At a Glance

| Property | Value |
|---|---|
| **Version** | `0.12.0` (`penelope-core` + `penelope-cli`) |
| **Workspace** | [`core/`](core) (shared Rust library), [`cli/`](cli) (ratatui TUI & CLI), [`apps/`](apps) (sample apps) |
| **Providers** | 35 providers & 32 catalog models ([`docs/PROVIDERS.md`](docs/PROVIDERS.md)) |
| **Tools** | 83 MCP tools ([`docs/PARTS.md`](docs/PARTS.md)) |
| **Config folder** | `.penelope/` in project root, falling back to `~/.penelope/` |
| **Desktop UI** | [LaertesAI/Penelope-Desktop](https://github.com/LaertesAI/Penelope-Desktop) (native Tauri 2 shell on the same `penelope-core`) |
| **Training Engine** | [LaertesAI/Panto-Engine](https://github.com/LaertesAI/Panto-Engine) (Apache 2.0 — Day/Night training for local specialist models) |

## Documentation

<details>
<summary><strong>Core Usage, CLI & Providers</strong></summary>

| Document | Covers |
|---|---|
| [`docs/CLI.md`](docs/CLI.md) | Commands, flags, keybindings, and slash commands |
| [`docs/PROVIDERS.md`](docs/PROVIDERS.md) | All 35 providers and 32 catalog models (generated from `core/src/providers.rs`) |
| [`docs/MODES.md`](docs/MODES.md) | Work modes, policy presets, access levels, and approvals |
| [`docs/PERMISSIONS.md`](docs/PERMISSIONS.md) | Allow / ask / deny rules per tool group |
| [`docs/SETTINGS.md`](docs/SETTINGS.md) | Every key in `config.json` |
| [`docs/CLAUDE-BACKEND.md`](docs/CLAUDE-BACKEND.md) | Driving the `claude` CLI with your existing login |
| [`docs/SESSIONS.md`](docs/SESSIONS.md) | Stored sessions, resume, and replay |
| [`docs/QUESTIONS.md`](docs/QUESTIONS.md) | Structured user clarification prompts before guessing |

</details>

<details>
<summary><strong>Architecture, Memory, Mitos & Security</strong></summary>

| Document | Covers |
|---|---|
| [`docs/PARTS.md`](docs/PARTS.md) | All components, versions, and the 83 MCP tools |
| [`docs/MEMORY-GRAPH.md`](docs/MEMORY-GRAPH.md) | Memory map, notes, knowledge graph, and Obsidian export |
| [`docs/MITOS.md`](docs/MITOS.md) | Mitos MCP extension (tool index & attachments) |
| [`docs/MITOS-BRIDGE.md`](docs/MITOS-BRIDGE.md) | Running Mitos in front of any third-party MCP server |
| [`docs/KERKIS-GATES.md`](docs/KERKIS-GATES.md) | Gates preventing untrusted external text from triggering risky tools |
| [`docs/TOOL-SCAN.md`](docs/TOOL-SCAN.md) | Scanning tool descriptions for prompt injections |
| [`docs/CLUSTERS.md`](docs/CLUSTERS.md) | Orchestrator, profiles, cascade, factories, apps, and mods |
| [`docs/AGENTS.md`](docs/AGENTS.md) | Agents written with `$name(...)` and the eight model families |
| [`docs/WORKFLOWS.md`](docs/WORKFLOWS.md) | Multi-agent steering scripts |
| [`docs/WHITEBOARD.md`](docs/WHITEBOARD.md) | Shared short-term project memory |
| [`docs/ROUTING.md`](docs/ROUTING.md) | Cost-aware routing with automatic escalation |
| [`docs/CLOUD.md`](docs/CLOUD.md) | Hosted factories blueprint (`penelope factory new --cloud`, hoster not live yet) |

</details>

<details>
<summary><strong>Benchmarks, Evals & Local API</strong></summary>

| Document | Covers |
|---|---|
| [`docs/RESEARCH.md`](docs/RESEARCH.md) | Measured runs with dates, including failures |
| [`docs/RUNS.md`](docs/RUNS.md) | Full run ledger with raw numbers |
| [`docs/EVAL.md`](docs/EVAL.md) | `penelope eval` and `penelope replay` |
| [`docs/MEMORY.md`](docs/MEMORY.md) | Memory speed and quality benchmarks |
| [`docs/PRIVACY-FACTORY.md`](docs/PRIVACY-FACTORY.md) | Privacy filter measurements on synthetic documents |
| [`docs/CHECKER.md`](docs/CHECKER.md) | Executable verification checker for code tasks |
| [`docs/CALIBRATION.md`](docs/CALIBRATION.md) | Per-model self-calibration |
| [`docs/SERVER.md`](docs/SERVER.md) | Local HTTP API (search, read, embed, rerank, redact) |
| [`docs/SEARCH.md`](docs/SEARCH.md) | Web search engines, ranking, scraper, and deep research ([`docs/DEEP-RESEARCH.md`](docs/DEEP-RESEARCH.md)) |

</details>

<details>
<summary><strong>Roadmap, Devlogs & Brand</strong></summary>

| Document | Covers |
|---|---|
| [`docs/ROADMAP.md`](docs/ROADMAP.md) | Built vs. planned capabilities and known limits |
| [`docs/DEVLOG.md`](docs/DEVLOG.md) | Engineering changelog after `v0.11.0` |
| [`docs/WORKSPACE.md`](docs/WORKSPACE.md) | Workspace structure (`core/` and `cli/`) |
| [`docs/DESKTOP.md`](docs/DESKTOP.md) | Desktop companion overview |
| [`brand/BRAND.md`](brand/BRAND.md) | Brand mark, lockup, and visual guidelines |

</details>

## License & Name

Penelope is released under the **Laertes Source-Available Non-Commercial Non-Derivative License 1.0** — free to download, inspect, and run for personal, educational, and non-commercial research use. No modifications, derivative works, redistribution, or commercial use without written permission. See [`LICENSE`](LICENSE). *(The companion training engine [Panto Engine](https://github.com/LaertesAI/Panto-Engine) is open source under Apache 2.0.)*

In the Odyssey, Penelope weaves a shroud for Laertes by day and unravels part of it by night (`penelope memory unravel` takes notes back the same way). Releases prior to `0.5.0` were named Kate (`katecli`) and Strix Forgery (`strix`).
