# Hosted factories

A hosted factory is a factory (`docs/CLUSTERS.md`) that runs on a Laertes server instead of your machine. You create it
here, the Laertes account backend stores the wish, and the agent on the server turns the wish into a local factory with
a systemd timer.

## Commands

| Command | What it does |
| --- | --- |
| `penelope cloud login` | Reads the key `lae_...` from stdin (a prompt on a terminal), checks it with `GET /api/v1/cloud`, saves it. The key is never an argument, so it stays out of the shell history. |
| `penelope cloud logout` | Deletes the saved key. |
| `penelope cloud status` | Plan, tokens of the month (used, limit, remaining), instances, factories, `apps: N planned`. |
| `penelope cloud plans` | The hosted plans with price, tokens, vCPU, RAM, factory limit and `apps: N planned`. No key needed. |
| `penelope cloud factories` | The hosted factories with state, runs and last run. |
| `penelope cloud factory stop\|start\|rm NAME` | Stop, start or delete one. The server applies it on its next poll. |
| `penelope factory new NAME --cloud (--every 3h \| --at HH:MM \| --cron "...") --goal TEXT [--profile P]` | Creates a hosted factory. `--dry` prints the request body and sends nothing. |
| `penelope cloud agent [--once]` | On the server: the agent loop. `--once` does one round. |

In the interface, `/factory new ... --cloud` asks the same questions as a local factory and then posts it. `/cloud status`,
`/cloud plans`, `/cloud factories` and `/cloud factory stop|start|rm NAME` mirror the command line. `/cloud login` only tells
you to run `penelope cloud login` in a terminal.

The schedule goes through the same normalizers as a local factory (`3H` becomes `3h`, `9:5` becomes `09:05`, `mon-fri`
becomes `1-5`) before it is sent. Exactly one of `--every`, `--at`, `--cron`. `--goal` is required. Without `--profile`
the server agent uses the base profile `solo`.

Errors: 402 names the hosted plans and `https://laertes.ai/#/pricing`, 403 (factory limit), 409 (name exists) and 400
(validation) print the text of the backend after `NOT created.`.

## From `factory new --cloud` to a running timer

1. `penelope factory new news --cloud --every 3h --goal "..." --profile research` posts to `POST /api/v1/cloud/factories`.
2. The backend stores it with `desired: running`.
3. The agent on the server polls `GET /api/v1/cloud/agent/sync` (every `poll_seconds`, clamped to 10 to 600).
4. For `running` and not present locally: `new_factory`, then `install` with yes (profile copy, registry entry, systemd user timer).
5. Goal, base profile or schedule changed: remove and create again. `stopped`: stop the timer, keep the factory. `deleted`: remove it.
6. The agent posts `POST /api/v1/cloud/agent/report` with state (`armed`, `stopped`, `removed`, `failed`), runs and last run from the local registry. A failure sends its error text as message.
7. A timer fire runs `penelope cluster run --profile NAME GOAL` on the server, like a local factory.

The agent records the names it created in `.penelope/cloud-agent.json`. A remote name that matches a local factory not in that
list is reported as `failed` and left alone, and a local factory the backend does not know is never touched. A network error
costs one round: the agent logs one line and tries again after 60 s.

## Environment

| Variable | Meaning |
| --- | --- |
| `LAERTES_API_KEY` | Customer key, wins over the saved file `~/.config/penelope/cloud.json` (mode 0600). |
| `LAERTES_API` | Backend address. Else config key `cloud.url`, else `https://laertes.ai`. |
| `LAERTES_AGENT_TOKEN` | Agent token `lai_` + 40 letters or digits, for `penelope cloud agent`. |

## The server unit

`deploy/penelope-cloud-agent.service` is a systemd system unit: user `penelope`, `EnvironmentFile=/etc/penelope/agent.env`,
`ExecStart=/usr/local/bin/penelope cloud agent`, `Restart=always`. The factory timers are systemd user timers of the user
`penelope`, so the user needs lingering (`loginctl enable-linger penelope`) and `XDG_RUNTIME_DIR` plus
`DBUS_SESSION_BUS_ADDRESS` in `agent.env` (comments in the unit file).

## Not built yet

- Payment: `orderable` stays false until it exists, and `penelope cloud plans` says so.
- The real hoster: provisioning an instance and installing the agent on it.
- App hosting: `max_apps` is shown as `apps: N planned`, nothing hosts an app.
- Spec answers of `/factory new --cloud` (rights, budget) are not part of the backend contract and are not sent.
