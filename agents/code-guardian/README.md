# code-guardian

**Superseded:** Penelope now has the Code Guardian as a task of a Blob (docs/BLOBS.md). It runs only while Penelope is open or the Blob is persistent. The script and timer here are the old way.

Blob that checks every new commit of the watched repositories, fixes small and certain bugs on its own branch, opens a pull request and sends one Telegram message per checked repository.

```bash
agents/code-guardian/install.sh          # systemd user timer, every 20 minutes
systemctl --user start code-guardian     # one run now
tail -f ~/.penelope/guardian/logs/$(date +%F).log
```

How one run works:

1. `gh api` reads the head of the default branch of each repository in `GUARDIAN_REPOS`. The first run only records it.
2. New commits are checked out in a clone under `~/.penelope/guardian/repos/`. Commits by "Laertes Code Guardian" are skipped.
3. The Penelope agent `code-guardian` (role `lead`) reviews at most 20 commits and writes `.guardian/report.json`.
4. The script runs the tests of the changed crates (`cargo test -p`), `npm test` or `pytest`. Red tests discard the fix.
5. A green fix goes to branch `guardian/<sha>` with a pull request. Nothing is merged automatically.
6. Telegram gets the result: commits, findings, fixes, tests, PR link.

Settings in `~/.penelope/guardian/guardian.env`: `GUARDIAN_REPOS`, `GUARDIAN_MAX_COMMITS`, `GUARDIAN_TEST_CMD`, `GUARDIAN_DRY=1`, `GUARDIAN_TELEGRAM_ENV`. Telegram reads only `TELEGRAM_BOT_TOKEN` and `TELEGRAM_HOME_CHANNEL` (default from `~/.hermes/.env`). The unit runs with `Nice=10`, `CPUQuota=200%` and `MemoryMax=4G`.

Limits: at most 30 changed lines per fix, no public API change. The Triad Wire Protocol, project graphs and token-saving parts are only touched for a crash, data loss or a security hole. The taint gate stays on: after reading commit text the model may be refused a test runner, so the script runs the tests itself.

Deutsch: siehe [README.de.md](README.de.md).
