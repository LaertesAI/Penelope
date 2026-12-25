# Guard team

Five Blobs check every update of a watched repository and every new Penelope version for breaking changes.

```bash
penelope agents guard-team                    # watches the project folder
penelope agents guard-team owner/name ~/code  # GitHub repositories or folders
```

In the window: "Set up guard team" in the list of Blobs.

## Roles

| Blob | Measured in code |
|---|---|
| `guard-breaking` | CLI flags and command words, tool names and required arguments, config keys, stored fields, Tauri command names against the calls of the window, locale keys, compile and test result |
| `guard-costs` | characters of system prompts and of the tool list per role, default models and prices |
| `guard-breakouts` | guard files, fewer refusals or check calls, protected lists, new process starts, network hosts, `unsafe` and environment changes, refusal probes |
| `guard-rules` | labelled AI output, stop, approval for payments, messages and deletion, training data, masked secrets, action log |
| `guard-lead` | merges the four results in code and writes the report |

All five have the access mode `read` and the tools `read` and `grep`. The check itself gives the model no tool.

## Order of a run

1. Code measures the old and the new state in the team's own clone below `~/.penelope/blob-guard/`.
2. No difference: no model call. The report is one line.
3. With differences: each role that has one asks the model once. It gets the list and parts of the diff.
4. The verdict is `ok`, `attention` or `breaking`. Code sets it. A model answer can raise `attention` to `breaking` and
   cannot lower it. Commit messages are not sent. Diff text is framed as untrusted data.

## Trigger

A new commit on the watched branch, a new pull request head (GitHub) and a new installed Penelope version. Every 20
minutes while Penelope is open, or in the own process of `guard-lead` (`penelope agents persist guard-lead on`). Each
commit is checked once.

## Model and limits

DeepSeek V4.1 Flash through OpenCode Go, else `deepseek-flash` with a DeepSeek key, else the `weak` role if its input
price is at most 0.6 USD per million tokens. Without such a model the verdict comes from code alone.

One run: at most 30,000 tokens and 0.02 EUR. A call that could pass a limit is left out. Each report names the model,
the calls, the tokens and the euro.

## Size limit

A prompt or tool list that grew by more than 500 characters (about 140 tokens) over the accepted version is a finding.
Both go out with every model call. An edited rule line is 100 to 300 characters; a new block of rules is longer. Small
growths add up against the accepted version until you accept them: `penelope agents guard-team accept`.

## Compile and test

Run for new commits of the watched branch, not for pull request heads (nobody reviewed that code). Fixed commands:
`cargo test --offline` for the changed crates, `node --test ui/*.test.js`, `node scripts/check-locales.mjs`. `--check CMD`
replaces them. On Linux they run in bubblewrap: no network, read-only file system, key folders hidden. Without
bubblewrap only your own `--check` command runs. A test that fails now and passed before is `breaking`. Tests that
failed before and fail again are one note in the report. The clones and build folders take about 1 GB per Rust repository.

## Commands

```bash
penelope agents guard-team check --base v1.0 --head main [--repo DIR] [--no-tests]
penelope agents guard-team run
penelope agents guard-team fix 2      # the task text of finding 2; starts nothing
penelope agents guard-team accept
penelope agents guard-team probe
```

The team changes, pushes and publishes nothing. Telegram (a switch of the task) sends only for `breaking` or a weakened
guard.

## What it does not see

- A check that stays in place with a weaker condition. The model sees the diff of guard files; code does not measure it.
- Renames count as removal plus addition. A moved check that is called fewer times looks like a removed one.
- The repository keeps no general label for AI-written messages. Code checks the two it has: the guardian's pull request
  text and the `AI:` mark in guard reports.
- Sizes of a commit are read from source text. The installed version is measured from the running program.

## Duties and sources

Regulation (EU) 2024/1689, read on 2026-12-25 on <https://ai-act-service-desk.ec.europa.eu>: Art. 50(1) tell people they
interact with an AI system, Art. 50(2) mark generated output, Art. 14(4)(e) a stop function (binds high-risk systems
only). The other duties are promises of this repository.
