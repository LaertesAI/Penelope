# Account, release lock and hosted factories

## Account and release lock

Penelope runs only with a signed-in Laertes account, and the account server keeps it locked until the first release.

| Command | What it does |
| --- | --- |
| `penelope login laertes` | Signs in through the browser (OAuth with PKCE) and waits 45 minutes for it, long enough to reset a forgotten password. `--device` shows a code for a machine without a browser. |
| `penelope logout laertes` | Ends the session on the server and removes the token. `/logout laertes` also closes the interface. |

- **Without an account** these work: `login`, `logout`, `auth`, `update`, `doctor`, `cloud`, `thalamos`, `help` and `version`. Every
  other command ends with exit code 1 and names the sign-in. `penelope` and `penelope agents` show the sign-in screen on a terminal.
- **The server decides.** `GET /api/desktop/me` answers `access.state` with `open` or `locked`. While it is not `open`, every
  start asks again, so Penelope opens with the first start after the release.
- **Offline.** An `open` answer is stored under `onboarding` in `~/.penelope/config.json`, which Penelope Desktop shares. From
  then on Penelope starts without a network, and factory timers need no sign-in of their own.
- **Ended sessions.** `penelope` and `penelope agents` ask again behind the start. A session that was ended on the website asks
  for a sign-in at the next start.
- **API keys.** `lae_...` pays for requests and is no sign-in. On a machine without a person, sign in once with `--device`, or
  set `LAERTES_API_KEY` to the token `pen_desk_...`.
- **Another `PENELOPE_HOME`.** Timers and the bot service start without that variable and read `~/.penelope`. Sign in once
  without the variable as well.
- **Hosted servers** with an agent token in `/etc/penelope/agent.env` run without an account; the backend decides there.

## Hosted factories

A hosted factory is a factory (`docs/CLUSTERS.md`) that runs on a Laertes server instead of your machine. You create it
here, the Laertes account backend stores the wish, and the agent on the server turns the wish into a local factory with
a systemd timer.

### Commands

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

Errors: 402 names the hosted plans and `https://62-83-75-122.sslip.io/#/pricing`, 403 (factory limit), 409 (name exists) and 400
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
`LAERTES_AGENT_TOKEN=` of `/etc/penelope/agent.env`. Model requests go to the Messages API address of the section
"Laertes server switch" below, not to `/api/v1/gateway`. The account commands (`cloud status`, factories) still use
the backend address from `LAERTES_API`, then the field `url` of the key
file, then the line `LAERTES_API=` of `/etc/penelope/agent.env`, then `https://62-83-75-122.sslip.io`. Penelope puts the address in at
every request and ignores the `base_url` stored in `config.json`, so a config of a cloned repository cannot send the key
to another host. Each request sends `X-Laertes-Role` with the role it was set for.

On a hosted server `penelope cloud agent` points main, weak and scout at the gateway when it starts (model
`deepseek-v4.1-flash`, a slot that already names a gateway model keeps it). Factory runs of the user `penelope` read the
agent token from `/etc/penelope/agent.env` (mode 0640, group `penelope`), so hosted runs count against the quota of the
instance owner.

## Laertes server switch

One master switch, `laertes_server.enabled`, decides whether Penelope talks to a Laertes server at all. It is off by
default. The server (the Messages API, with a privacy layer and lossless compression in front of the provider) is not
live yet, so the client path is built and switched off.

While the switch is off:

- `penelope cloud ...` (every verb except `help`), `penelope factory new --cloud`, `/cloud`, `/factory new --cloud`,
  `penelope provider use laertes` and `penelope cloud agent` fail with the exact text `Laertes servers are not active
  yet`. The exit code is 2. No socket is opened.
- A model setting with `"gateway": "laertes"` is refused at the request with the same text. Nothing is sent.
- Local work stays as it is: sessions, factories without `--cloud`, clusters, memory, files, and the providers with
  your own keys (OpenAI, Anthropic, DeepSeek, Ollama and the rest) go straight to their own hosts. They never pass
  through a Laertes server, on or off.
- `penelope cloud help` still prints the help.

Turn it on:

```bash
# ~/.penelope/config.json (the user config; a project config is never read for the switch or the address)
{"laertes_server": {"enabled": true, "messages_api_url": "https://62-83-75-122.sslip.io/api/v1/messages"}}

# or for one shell
LAERTES_SERVER_ENABLED=1 penelope cloud status
```

`LAERTES_SERVER_ENABLED` (`1`, `true`, `on` or `0`, `false`, `off`) wins over the file. `messages_api_url` can be
overridden by `LAERTES_MESSAGES_API_URL`; it needs `https://`, or `http://` for `localhost` and `127.0.0.1`. A trailing
slash is dropped.

While the switch is on, a request of the provider `laertes` goes to the Messages API with the key `lae_...` of the user
or the agent token `lai_...` of a hosted server (same key order as above):

| Request | URL | Header |
|---|---|---|
| OpenAI shape, what Penelope sends | `POST {messages_api_url}/v1/chat/completions` | `Authorization: Bearer KEY` |
| Anthropic shape (server side, not used by the provider) | `POST {messages_api_url}/v1/messages` | `x-api-key: KEY`, `anthropic-version: 2023-06-01` |
| Model list | `GET {messages_api_url}/v1/models` | `Authorization: Bearer KEY` |

The body is the body Penelope already builds, and streaming (SSE) works as before. Two more headers go out:
`Idempotency-Key` (one random id per logical request; the retries after a 429, a 5xx or a refused stream carry the same
id, so the server counts the request once) and `X-Laertes-Role` (set by `provider use laertes --role R` and by the
hosted agent for main, weak and scout). The server answers errors as `{"error": {"message", "type", "code"}}`: 401
`invalid_api_key`, 429 `quota_exceeded`, `rate_limited` or `too_many_concurrent` (with `Retry-After`), 400
`invalid_request`, 404 `model_not_found`. A used-up quota is not retried (reasons below).

## Credits, windows and pay-as-you-go

A credit is 1 cent (0.01 EUR). Every number Penelope shows for credits is in this unit; the server counts finer
internally, and the headers carry integers (remaining credits rounded down, spent credits rounded up).

Every answer of the Messages API, success or refusal, carries the state of the credits in response headers. Penelope
reads them only while the switch is on and only for requests that went to the Messages API; another provider's headers
are ignored.

| Header | Value |
|---|---|
| `x-laertes-quota-state` | `ok`, `warn` (80 %), `critical` (95 %) or `stopped` |
| `x-laertes-credits-5h-remaining`, `-7d-`, `-month-` | integer credits or `unlimited` |
| `x-laertes-reset-5h`, `-7d`, `-month` | Unix seconds: when the oldest credits leave the window (0: the window is empty); the month: start of the next month |
| `x-laertes-payg-spent`, `x-laertes-payg-limit` | pay-as-you-go credits spent this month, and your spending limit (0: pay-as-you-go is off) |
| `x-laertes-region` | `eu`, `us` or `other`: where the model route runs. The value promises nothing beyond itself. |
| `x-laertes-quota-reason` | only on a refusal, see below |
| `x-laertes-billing` | `platform` or `own_key`: who pays the model provider |
| `x-laertes-fee` | credits as a decimal string such as `0.042`: the platform fee reserved for the request under `own_key`, `0` under `platform` |
| `x-laertes-request-id` | id of the request, for support |

What Penelope does with them:

- `penelope cloud status` (and `/cloud status`) prints a block with the state, the model and the region, the credits
  left in the 5h window, the 7d window and the month, the reset times in local time, and pay-as-you-go spent against
  the limit. The command line reads the last answer from `~/.penelope/laertes-quota.json`, which every request
  refreshes. A region other than `eu` gets no extra text.
- At `warn` and `critical` Penelope prints a hint of two lines at the end of the turn, once per state change: a second
  turn in the same state says nothing, `warn` to `critical` says it again, and `warn` after a pass through `ok` is news
  again. The `stopped` state prints no hint, because the refusal tells you. The hint names what is left and picks the
  advice from the numbers. The limit with the fewest credits left is the tight one.
  - A window is tight: wait until the reset time (local clock time and minutes).
  - The month is tight and pay-as-you-go is off: set a spending limit or upgrade the plan. With room left it names
    spent and limit; with the limit reached it says to raise it or upgrade.
  - Always: switch to a cheaper model with `penelope provider use laertes --model NAME` (in the TUI: `/model`).
- The hint is an event `notice` in `penelope ask --json`, a line on stderr in plain mode, and a note in the TUI.
  It is English; the notices of Penelope are not translated yet.

Refusals use the normal error body. The message names the reset time and is shown as the server wrote it.

| Status | `x-laertes-quota-reason` | Meaning | Retried |
|---|---|---|---|
| 429 | `window_5h_exhausted` | the 5h window is used up | no |
| 429 | `window_7d_exhausted` | the 7d window is used up | no |
| 402 | `quota_exhausted` | the month is used up and pay-as-you-go is off | no |
| 402 | `payg_limit_reached` | your pay-as-you-go spending limit is reached | no |
| 429 | `too_many_concurrent` | too many requests at once | yes, after `Retry-After` |
| 401 | `byok_key_rejected` | the provider refused your own key (see "Own provider key") | no |
| 403 | (code `policy_blocked`) | a company policy refused the request; the message names the rule, never the text | no |

A refusal that is not retried ends the turn at once with the message of the server as the error. The turn leaves no
half-written exchange in the history, the session stays open, and the next turn works as soon as you have fixed the
cause (waited for the reset, raised the limit, changed the plan or the request).

## Own provider key

With your own key at the model provider, the provider bills you and the platform charges only a fee in credits.
Set `LAERTES_PROVIDER_KEY` to the key, or name another variable in the user config:

```json
{"laertes_server": {"enabled": true, "provider_key_env": "MY_PROVIDER_KEY"}}
```

`LAERTES_PROVIDER_KEY` wins; `provider_key_env` is empty by default. Only while the switch is on, every request to the
Messages API then carries `X-Laertes-Provider-Key: KEY` and `X-Laertes-Billing: own_key`. Nothing is sent when the
variable is empty, holds a line break, or the switch is off, and no other host ever gets the key.

`penelope cloud status` shows `billing: own_key (platform fee ~0.042 credits)` or `billing: platform`. The key is never
printed, logged, stored in `laertes-quota.json`, or part of a notice. A provider key that appears in an error text of the
server is replaced by `[key]`. If the provider refuses the key, the server answers 401 with reason `byok_key_rejected`;
Penelope shows its message, does not retry, and the turn ends. Fix the key and ask again.

## Environment

| Variable | Meaning |
| --- | --- |
| `LAERTES_API_KEY` | Customer key, wins over the saved file `~/.config/penelope/cloud.json` (mode 0600). |
| `LAERTES_API` | Backend address. Else the field `url` of `~/.config/penelope/cloud.json`, else `https://62-83-75-122.sslip.io`. An address on `laertes.ai` is refused, because the domain lapsed. It must start with `https://`; `http://` works only for `localhost` and `127.0.0.1`. A project `.penelope/config.json` is never read for it, so a cloned repository cannot send your key to another server. |
| `LAERTES_PROVIDER_KEY` | Your own key at the model provider, sent to the Messages API only while the switch is on (section "Own provider key"). |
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
