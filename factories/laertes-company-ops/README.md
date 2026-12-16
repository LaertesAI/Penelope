# Laertes Company Ops

Weekday morning report at 08:00 to Telegram: open pull requests of LaertesAI, Dependabot and secret-scanning alerts, load, swap, disk and containers with restarts on this machine.

```bash
factories/laertes-company-ops/install.sh               # systemd user timer, Mon to Fri 08:00
systemctl --user start company-ops                     # one report now
cat ~/.penelope/company-ops/report-$(date +%F).md
```

One run:

1. `company-ops.sh` collects the raw data into `~/.penelope/company-ops/raw-DATE.md` (`gh`, `uptime`, `free`, `df`, `docker inspect`, `systemctl --user list-timers`).
2. `penelope ask` writes the report from that file, at most 25 lines, ending with "Heute zuerst:".
3. `penelope-telegram` sends it. Raw files older than 14 days are deleted.

Why a script and no `penelope factory` profile: factory scouts may only run commands of the safe list (`gh` and `docker` are not on it), and after reading outside data the taint gate refuses a network send. Both are wanted safety rules, so collecting and sending stay outside the model. Measured on 2026-12-15: the profile run failed with "keine PR-/Security-/Ops-Daten"; the script run sent the report in 110 s.

`telegram-notify.sh` (installed as `penelope-telegram`) reads only `TELEGRAM_BOT_TOKEN` and `TELEGRAM_HOME_CHANNEL`, from the environment or `~/.hermes/.env`.

The machine block exists because a full swap (31 of 31 GiB) and a container in a restart loop (19,513 restarts) slowed the owner's PC on 2026-12-15 unnoticed.
