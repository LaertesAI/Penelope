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
7. A timer fire runs `penelope cluster run --profile NAME -- GOAL` on the server, like a local factory. The `--` ends the options, so a goal that starts with `--dry` or `--profile` is a goal and never a flag.

The agent records the names it created in `.penelope/cloud-agent.json`. A remote name that matches a local factory not in that
list is reported as `failed` with the message `a local factory with this name exists` and left alone, a delete wish for such a
name included. A delete wish for a name that does not exist locally is reported as `removed`. A local factory the backend does not know is never touched.

After a successful sync the agent also removes every factory in `cloud-agent.json` that the sync no longer lists (timer, registry entry, profile), then drops the name. A sync answer without a `factories` list counts as a failed round and removes nothing. A missing or unreadable `cloud-agent.json` counts as empty and never blocks applying. A network error
costs one round: the agent logs one line and tries again after 60 s.

`at` and cron schedules run in the time zone of the server, which the backend sets to Europe/Berlin.

## Model usage

The Laertes model gateway meters the tokens of the plan. It is an OpenAI-compatible endpoint at the backend address plus
`/api/v1/gateway` (contract in `backend/docs/gateway.md` of the web repository). The backend writes one usage event per
request and answers 429 `quota_exceeded` once the monthly quota is used up. Penelope shows that text and does not try
the request again. Penelope itself posts no usage events; the backend refuses events with provider `laertes` from
clients.

The provider `laertes` sends a model to the gateway:

```bash
penelope cloud login                              # saves the key lae_... in ~/.config/penelope/cloud.json
penelope provider use laertes                     # main model deepseek-v4.1-flash through the gateway
penelope provider use laertes --role weak --model deepseek-v4.1-flash
penelope models laertes                           # the models of the gateway catalog
```

The key comes from `LAERTES_API_KEY`, then the key file, then `LAERTES_AGENT_TOKEN`, then the line
`LAERTES_AGENT_TOKEN=` of `/etc/penelope/agent.env`. The address comes from `LAERTES_API`, then the field `url` of the key
file, then the line `LAERTES_API=` of `/etc/penelope/agent.env`, then `https://laertes.ai`. Penelope puts the address in at
every request and ignores the `base_url` stored in `config.json`, so a config of a cloned repository cannot send the key
to another host. Each request sends `X-Laertes-Role` with the role it was set for.

On a hosted server `penelope cloud agent` points main, weak and scout at the gateway when it starts (model
`deepseek-v4.1-flash`, a slot that already names a gateway model keeps it). Factory runs of the user `penelope` read the
agent token from `/etc/penelope/agent.env` (mode 0640, group `penelope`), so hosted runs count against the quota of the
instance owner.

## Environment

| Variable | Meaning |
| --- | --- |
| `LAERTES_API_KEY` | Customer key, wins over the saved file `~/.config/penelope/cloud.json` (mode 0600). |
| `LAERTES_API` | Backend address. Else the field `url` of `~/.config/penelope/cloud.json`, else `https://laertes.ai`. It must start with `https://`; `http://` works only for `localhost` and `127.0.0.1`. A project `.penelope/config.json` is never read for it, so a cloned repository cannot send your key to another server. |
| `LAERTES_AGENT_TOKEN` | Agent token `lai_` + 40 letters or digits, for `penelope cloud agent`. |

## The server unit

`deploy/penelope-cloud-agent.service` is a systemd system unit: user `penelope`, `EnvironmentFile=/etc/penelope/agent.env`,
`ExecStart=/usr/local/bin/penelope cloud agent`, `Restart=always`. The backend writes the same unit in its cloud-init (`backend/cloud/templates/cloud/cloud-init.yaml` of the web repository); both files say that they must match. The factory timers are systemd user timers of the user
`penelope`, so the user needs lingering (`loginctl enable-linger penelope`) and `XDG_RUNTIME_DIR` plus
`DBUS_SESSION_BUS_ADDRESS` in `agent.env` (comments in the unit file).

## Release for the servers

A new server downloads one archive and checks its SHA-256 before it starts anything. `scripts/release-linux.sh [OUTDIR]`
builds the release binary and writes `OUTDIR/penelope-linux-x86_64.tar.gz` (the binary `penelope` at the root of the
archive) and `OUTDIR/penelope-linux-x86_64.tar.gz.sha256`. `.github/workflows/release.yml` runs it on a tag `v*`,
checks that `penelope --version` names the tag and attaches both files to a GitHub release. No release exists yet, and
the workflow runs once GitHub Actions is unblocked. The backend needs the URL of the archive and the first word of the
`.sha256` file in `PENELOPE_RELEASE_URL` and `PENELOPE_RELEASE_SHA256`; without both it creates no server.

## Not built yet

- A release of Penelope on GitHub (see above) and the real hoster call, which is not tested against the real API.
- The model picker of the full screen interface lists no gateway models; `penelope models laertes` and
  `penelope provider use laertes --model NAME` set them.
- Payment: `orderable` stays false until it exists, and `penelope cloud plans` says so.
- App hosting: `max_apps` is shown as `apps: N planned`, nothing hosts an app.
- Spec answers of `/factory new --cloud` (rights, budget) are not part of the backend contract and are not sent.
