# Blobs that work on their own

## Triggers

A Blob has tasks: **schedule** (every N, or daily at HH:MM), **new commits** in watched repositories, or **Code
Guardian**. Set them in the window: the gear of a Blob, "Automatik".

Tasks run only while the Penelope window is open, or in the own process of a persistent Blob. A run that was missed
while neither ran is made up once.

## Reports

Every run leaves one report in the chat of the Blob: trigger, result, steps, duration, cost, pull requests. An error
names its cause and the setting it belongs to. Checks with nothing to do share one line per day. A report costs no
model call.

## Code Guardian

The template creates the Blob `code-guardian`. Rules: its own clone under `~/.penelope/blob-guardian/`, tests run
outside the model, at most 30 changed lines per fix, a branch `guardian/<sha>` and a pull request, never a push to the
default branch, no merge. Telegram is off until you switch it on; it uses the chat paired with `penelope bot`, else
the two Telegram keys of the file you name.

Commit text is outside text. With the gate on `ask` (the default) the Blob reads and reports, and a fix waits for your
yes; the report then comes from its answer instead of `.guardian/report.json`. A turn in which no tool call worked is
reported as "not reviewed", never as an empty list of findings.

It replaces `agents/code-guardian/guardian.sh` and its timer. While `code-guardian.timer` is on, the window offers
"Alten Dienst abschalten". Nothing changes without that click.

## Guard team

`penelope agents guard-team` installs five read-only Blobs that check every update for breaking changes. See
[GUARD-TEAM.md](GUARD-TEAM.md).

## Persistent Blobs and teams

```bash
penelope agents persist NAME on --daily-eur 1     # or off; teams persist NAME on|off
penelope agents persist NAME                      # state
```

The window has the same switch. Only you can turn it on; no model tool reaches it.

A persistent Blob is its own process (`agents serve NAME`): a systemd user service, a launchd agent or a Windows logon
task. One per Blob, restarted after a crash. It keeps running when Penelope closes and starts again at logon.
The window and the terminal send their messages to it. It keeps its virtual desktop alive.

Stop: the stop button, the web page (cancels the run, else pauses until the next message) or `persist NAME off`.

## Limits

- Daily limit in EUR (default 1) on top of the Blob's budget. A team counts what its members spend in its process.
- A question waits, up to 24 hours, until you answer in the window or on the web page. Nothing is approved on its own.
- With the window closed, the web page sees one project folder (the instance that holds the link), cannot add or
  remove Blobs and cannot start workflows.
- Linux: without `loginctl enable-linger` the service ends at logout.
- macOS and Windows units are generated and tested as text only.
