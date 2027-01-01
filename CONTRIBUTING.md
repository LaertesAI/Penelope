# Contributing to Penelope

Thank you for your interest in Penelope (`LaertesAI/Penelope`).
One developer maintains this repository, so replies can take a few days.

## License and Pull Request Permission

Penelope is licensed under the **Laertes Source-Available Non-Commercial Non-Derivative License 1.0** (see [`LICENSE`](LICENSE)).

- **Issues (bug reports, feature proposals, benchmark reproductions):** Always welcome. No prior permission is needed.
- **Pull requests (code, docs, tests):** Because the license forbids derivative works without permission, **open an issue first** and wait for a written `"yes"` from a maintainer before submitting a PR.
- **Narrow PR permission:** Once a maintainer approves an issue for a PR, you are granted limited permission to fork this repository and create a branch solely to develop and submit that pull request back to `LaertesAI/Penelope`.
- **Inbound contribution license:** By submitting a pull request, you confirm that you have the right to contribute the work and grant Laertes AI a perpetual, worldwide, royalty-free, irrevocable license to use, modify, distribute, and re-license your contribution under the project's current and future licenses (including commercial licenses).

> Looking for a permissive OSI Open-Source repo to contribute PRs directly without waiting? Check out [`LaertesAI/laertes-search`](https://github.com/LaertesAI/laertes-search) (MIT License).

## Before You Write Code

1. Search open and closed [issues](https://github.com/LaertesAI/Penelope/issues).
2. Read [`docs/ROADMAP.md`](docs/ROADMAP.md) to see known limitations and planned work.
3. Open an issue describing the bug or change, and wait for maintainer confirmation.
4. Keep each pull request focused on **one change** with a clear one-sentence title.

## Workspace Layout

This Cargo workspace contains three crates:

| Crate | Path | Responsibility |
|---|---|---|
| `penelope-core` | `core/` | Agent loop, tool engine, privacy/masking filter, memory & project graph, MCP server, workflows, multi-provider routing |
| `penelope-cli` | `cli/` | Terminal UI (`ratatui`), CLI subcommands, headless runner |
| `laertes-pii` | `crates/laertes-pii/` | Deterministic PII and secret redaction library |

## Local Development and Verification

Requirements: **Rust 1.82+** (stable toolchain).

Run all checks locally before opening a pull request. Tests must **never** call live LLM APIs or the public network:

```sh
# 1. Run workspace unit & integration tests (offline, deterministic)
cargo test --workspace < /dev/null

# 2. Check formatting and lints with zero new warnings
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

# 3. Verify release build
cargo build --release
```

For fast inner-loop iteration on core logic:

```sh
cargo test -p penelope-core --lib < /dev/null
```

## Engineering Rules for Penelope

| Rule | Requirement |
|---|---|
| **Privacy filter first** | Every tool output that reaches an LLM passes the privacy/masking filter (`laertes-pii` / masking pipeline). Never weaken or bypass redaction. |
| **Safe policy boundaries** | Any tool that mutates files outside `.penelope` or runs commands outside the safe list must respect `edit_policy` / `run_policy` and ask confirmation when required. |
| **Concise tool output** | First line of a tool result summarizes what happened in under 160 characters. Refusals start with `NOT`, naming the reason and the safe next step. |
| **Offline tests for new behavior** | Every bug fix or feature includes at least one deterministic unit test that makes no network or model calls. |
| **Honest numbers** | Any benchmark or token-saving claim must cite model, date, task set, and run count. Unmeasured claims must say so explicitly. |
| **Docs stay in sync** | Changing a CLI flag, command, config key, or policy requires updating the corresponding file in `docs/` in the same PR. |
| **Zero secrets in diffs** | Never commit API keys, tokens, passwords, session transcripts, or private hostnames. |

## Writing Style

- Code, comments, commit messages, and documentation are in **English**.
- Keep sentences short and concrete; name exact files, symbols, and measured numbers.
- Commit messages summarize **what changed and why** in one clear sentence (e.g. `fix(llmstream): abort stalled SSE streams after 120s without content`).

## Reporting Security Issues

**Do not open a public GitHub issue for security vulnerabilities.**

Report vulnerabilities privately via GitHub Security Advisories:
- https://github.com/LaertesAI/Penelope/security/advisories/new

Include the version/commit, minimal reproduction steps, and replace any real keys, tokens, or passwords with dummy placeholders. See the organization-wide [`SECURITY.md`](https://github.com/LaertesAI/.github/blob/main/SECURITY.md) for what counts as in-scope.
