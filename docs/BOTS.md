# Bots: Telegram and Slack

A two-way chat bot inside the core (`core/src/bots.rs`, command `penelope bot`). It needs no public server: Telegram uses long polling, Slack uses Socket Mode (the bot opens the websocket).

## Setup

```
penelope bot setup telegram     token from @BotFather, then a pairing code
penelope bot setup slack        bot token (xoxb-) and app-level token (xapp-, Socket Mode on, scopes im:history, chat:write, files:read, files:write)
penelope bot run                answer in the foreground (or: run telegram, run slack)
penelope bot install            write the user service unit, print it, start it (--print writes and prints only)
penelope bot status | stop | test
```

`run` works for one bot in its own process. With both bots on, it starts one child per bot. `~/.penelope/bot-telegram.pid` and `bot-slack.pid` hold the process id and its start time, so one token has one process on a PC.

Penelope Desktop has the section "Telegram & Slack" in its settings: it checks and stores the token, shows the pairing code and switches a bot on. The window starts the bot as a process below it, and the bot ends within 5 seconds after the window is gone. `penelope bot install` keeps a bot running without a window.

The unit is `~/.config/systemd/user/penelope-bot.service` (Linux), `~/Library/LaunchAgents/ai.laertes.penelope-bot.plist` (macOS) or a scheduled task from `~/.penelope/penelope-bot-task.xml` (Windows). A service does not see variables of your shell: put the token in the credential store (setup does) instead of the environment.

## Tokens

Environment variable (`PENELOPE_TELEGRAM_TOKEN`, `PENELOPE_SLACK_BOT_TOKEN`, `PENELOPE_SLACK_APP_TOKEN`, or the name in `bots.KIND.token_env`), else the credential store (`auth.rs`). `config.json` never holds a token. Logs, errors and replies pass `redact`; a Telegram URL holds the token, so every transport error is masked.

## Pairing

Only paired chats are served. `setup` shows a code of 8 characters: valid 10 minutes, 5 tries. Send it to the bot in a private chat (Telegram groups are ignored; Slack serves direct messages). An unknown sender gets no answer and is logged once in `bots.log` (id only, never the text). The state (offset, pairings, session ids) is `~/.penelope/bots-state.json`, mode 0600. A project folder cannot bring its own list, and the `bots` part of a project config is ignored: switch, limits, `token_env` and `api_base` come from the home config.

## What a chat can do

| Message | Effect |
|---|---|
| text | a turn of the normal chat engine (`backend::Chat`), the same permissions as a terminal session |
| `/blob NAME text` | a turn of the blob NAME (`agentchat`) |
| `/status` `/stop` `/new` `/sessions` `/resume N` `/help` | state, stop the turn, new session, list, go on with a session |
| `/file PATH`, `/get SHA` | send a file of the project or a stored attachment (limit `bots.KIND.max_file_mb`, default 10) |
| a file or photo | stored through the attachment path; the model reads it with `attachment_read` |

Slack swallows messages that start with `/`; write `!status` there.

Progress is one message edited at most every 2 seconds, then a "Done" note. Answers over 4000 characters are split (a code block is closed and reopened across the cut). Formatting is Telegram HTML or Slack mrkdwn; when the platform refuses it, the text is sent again as plain text. 429 waits for `retry_after`; network errors back off 1, 2, 4, 8 seconds.

## What a remote message cannot do

- raise permissions, answer its own approvals, change the config, release the cursor (those live in the terminal or desktop process);
- expand `@file` or run a plugin slash command: the text goes to the model as plain text;
- answer "always" on an approval: the button is not offered, so no yes from a phone writes the settings.

Questions and approvals of the agent arrive as messages with buttons. The button data holds a random request id; a press from another chat, an unpaired user, an old or forged id, or a question that is no longer open does nothing. `/stop` and the end of a turn close open questions.

## For a settings screen

`bots::state(ctx)` returns JSON per bot (enabled, where the token comes from, paired chats, pairing seconds left, file limit), `running` (the process id or null) and the unit path; no token and no code. `bots::save(ctx, patch)` takes `{"telegram": {"enabled", "max_file_mb"}, "slack": {...}, "unpair": {"kind", "chat"}}`.

## Tests

`cargo test -p penelope-core bots::` uses a recording transport and the local fake HTTP server (`llm::fake`); no message is sent. The Slack websocket itself is not covered by a test.
