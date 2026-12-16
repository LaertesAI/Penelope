# argos

Blob that fixes harness bugs the person reports while they keep working. Named after the dog that recognised Odysseus.

```bash
penelope error "the send button in the Blob chat does nothing"   # or /error ... in the app and the terminal UI
penelope error list                                              # state and pull request of every report
agents/argos/install.sh                                          # runner, Blob and systemd user units
tail -f ~/.penelope/argos/logs/$(date +%F).log
```

How one report travels:

1. `/error TEXT` (Penelope Desktop, terminal UI) or `penelope error TEXT` writes `~/.penelope/bugs/<id>.json` with the text, the source and masked context (view, session, recent interface errors).
2. Penelope Desktop also reports its own script errors. Such a report waits in state `watch` and is queued only when the same error comes back, so one glitch never starts a model run.
3. `argos.path` starts `argos.service` as soon as a report file appears; `argos.timer` runs it every 15 minutes as a fallback.
4. `argos.sh` makes fresh worktrees of `LaertesAI/Penelope` and `LaertesAI/Penelope-Desktop` on branch `argos/<id>` and lets the Blob `argos` find the cause and build a fix with a test.
5. The script runs the tests itself (`cargo test -p` for changed crates, `cargo test --lib` in `src-tauri`, `npm test`). Red tests discard the fix.
6. A green fix goes to a pull request per changed repository. Nothing is merged automatically.
7. The report file gets `fixed`, `no_fix` or `failed` with the pull requests and a summary. Penelope Desktop shows the result in the chat; Telegram gets one message when it is configured.

Settings in `~/.penelope/argos/argos.env`: `ARGOS_REPOS`, `ARGOS_AUTO_PER_HOUR` (default 2 runs per hour for app-made reports), `ARGOS_DRY=1`, `ARGOS_TELEGRAM_ENV`. The unit runs with `Nice=10`, `CPUQuota=200%` and `MemoryMax=4G`.

Limits: the Triad Wire Protocol, project graphs and token-saving parts are only touched for a crash, data loss or a security hole. The taint gate stays on. No function, setting or navigation is removed.

Deutsch: siehe [README.de.md](README.de.md).
