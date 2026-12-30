# Settings

`.penelope/config.json` with its defaults. `penelope init` and `penelope setup --here` start a new project from `~/.penelope/config.json` when it exists, so the main model and privacy level chosen once carry over:

```json
{
  "main": {"kind": "claude-cli", "model": "sonnet"},
  "weak": {"kind": "claude-cli", "model": "haiku"},
  "run_policy": "safe",
  "temp": "ssd",
  "edit_policy": "ask",
  "route": "fixed",
  "route_context_limit": 100000,
  "test_command": "",
  "test_attempts": 3,
  "delegate": "auto",
  "search": {"kind": "auto", "fanout": true, "cache": true, "cache_ttl": 3600, "limit": 8, "language": "en", "safe": true,
             "jina": false, "wikipedia": false, "api_url": "", "urls": [],
             "rerank": {"enabled": false, "url": "", "api_key_env": "RERANK_API_KEY"}},
  "reader": {"enabled": true, "url": "", "api_key_env": "PENELOPE_READER_API_KEY"},
  "privacy": "rules",
  "privacy_answers": true,
  "language": "auto",
  "auto_learn": true,
  "roles": {},
  "mode": "auto",
  "agent_verify": true,
  "auto_skills": true,
  "suggest_builds": true,
  "update": {"url": "", "channel": "stable", "public_key": ""},
  "screencodec": {"command": "", "hosts": "", "images": "", "args": "", "desktop": "ask", "desktop_input": "off", "input_cmd": ""},
  "cursor": {"command": "", "enabled": true},
  "eur_per_usd": 0.92,
  "prices": {"opus": [4.0, 20.0], "sonnet": [2.0, 10.0], "haiku": [0.1, 0.5]},
  "global_memory": null,
  "plugin_dirs": null,
  "plugin_home": null,
  "clipboard": {"read": "", "write": ""}
}
```

| Setting | Values | Effect |
|---|---|---|
| `main`, `weak`, `scout` | `kind` is `claude-cli`, `openai` or `anthropic` | The HTTP kinds take `base_url`, `model`, `api_key_env` and optionally `effort` (`low`, `medium`, `high`, `max`, or an OpenCode level). `anthropic` also takes `max_tokens` (default 16000) and `api_version`. Without `scout` the scout uses `weak`. Search stays client-side by default; the local server is in [`docs/SERVER.md`](SERVER.md) and the remaining APIs are in [`docs/SERVER-APIS.md`](SERVER-APIS.md). |
| `run_policy` | `safe`, `all` | `safe` runs read-only and build commands without shell operators. Every other command asks in the interface and is refused outside it. `all` runs every command. |
| `edit_policy` | `ask`, `all`, `never` | `ask` asks before every change to a file. `all` changes files without a question. `never` refuses every change. |
| `test_command` | shell command | Empty means the test loop is off. After a successful `write` or `edit`, Penelope runs the command in the project or the call's `cwd` and adds its last 20 lines to the tool result. It is a normal shell command, not another tool call. |
| `test_attempts` | number, default 3 | Failed test runs in one turn before the loop stops. The next tool result says `TEST LOOP STOPPED`; no further tool runs in that turn and the main model answers with the failure. A new user turn starts the count again. A cluster part uses its profile's `test_command` only, so the loop stays off there by default. |
| `recorder` | `off`, `on` | Default `off`. `on` appends every tool call of the model loop to `.penelope/recorder/SESSION.jsonl` (mode 0600), with secrets redacted. Nothing is sent. `penelope replay sessions`, `show`, `checkpoints` and `verify` read it offline. See [`docs/RECORDER.md`](RECORDER.md). |
| `delegate` | `auto`, `web`, `offer`, `off` | `auto` sends every search to the scout, the main model has no search tools. `web` sends web research only. `offer` lets the main model choose. `off` has no scout. |
| `search` | object | `kind` is `auto`, `startpage`, `duckduckgo`, `bing`, `searxng`, `brave`, `tavily`, `exa`, `firecrawl`, `wikipedia`, `api` or `off`. `fanout` asks all configured engines and merges; `cache` and `cache_ttl` keep a query; `limit`, `language`, `safe`; `jina` sends a JavaScript page to `r.jina.ai`; `wikipedia` adds it to the normal fanout. `api_url` is a server search API (`POST` with `{query, language, country, safe, recency, limit, page}`; `server_api_key_env` names its bearer key); `urls` lists several SearXNG instances; `rerank` is `{enabled, url, api_key_env}` and reorders the top hits with `{query, documents, top_k}`. Key variables: `api_key_env` (Brave), `tavily_api_key_env`, `exa_api_key_env`, `firecrawl_api_key_env`, `PENELOPE_SEARCH_API_KEY`, `RERANK_API_KEY`; the reader row names `PENELOPE_READER_API_KEY`. `penelope login tavily|exa|firecrawl|brave|search|rerank|reader` stores a service key. `penelope search health [--probe]` shows or measures each engine. |
| `reader` | `enabled`, `url`, `api_key_env` | The P1 reader endpoint. Empty `url` means no server reader; static HTML and local PDF still work. `POST {url, max_chars, formats:["markdown"], wait_ms}` must answer `{title, author, published, markdown, links, final_url, content_type}`. A private, loopback or unresolved target is refused before the request. |
| `privacy` | `rules`, `pii`, `off` | `rules` masks secrets. `pii` also masks names, addresses, phone numbers, e-mail addresses, IBANs, tax ids and birth dates. `off` passes everything unchanged. |
| local privacy policy | files | Not in `config.json`. `~/.penelope/privacy-policy.json` (user), `~/.penelope/privacy-policy.org.json` (organization copy) and `.penelope/privacy-policy.json` (project) hold rules in the format of the Laertes Messages API: `{"defaults": true, "rules": [{"id": "codenames", "type": "term", "values": ["Project Odysseus"], "action": "block"}]}`. Types `term`, `regex`, `cidr`, `marker`, `path`; actions `block` (refuses the turn or the tool result, names the rule id, never the text), `redact` (reversible placeholder, restored only for the person) and `replace` (final). On by default with built-in rules for private keys, `.env` files and content, credential files and `laertes:block`. A project file only adds rules: it cannot switch the built-in rules off and cannot reuse an id of an earlier file. No tool reads or writes the files, and `penelope privacy policy` is closed to models. A file that does not parse, is over 5 MB or is no regular file stops every request. `"defaults"` is `true`, `false` or a list of built-in ids to switch off (`["default.env-content"]`); a project file cannot switch any off. With a policy file, ScreenCodec and plugin MCP servers no longer attach straight to the claude command (the model reaches them through `mcp_call` and `screen`, which pass the policy). Known gap: pictures are not read, so the policy cannot see text inside an image. Span assist (opt-in, off by default): `"assist": {"mode": "spans", "max_span": 60, "timeout_ms": 8000, "on_failure": "pass"}` (or `"assist": "spans"`) in any policy file. The model of `roles.filter` then reads the text after the fixed rules and the policy rules have redacted it and lists extra spans, an exact substring and a class each (`name`, `address`, `phone`, `email`, `iban`, `tax_id`, `birth_date`, `secret`, `internal`). It never rewrites text. A span counts only when it occurs verbatim in the text, on one line, with 3 to `max_span` characters, outside an earlier mask and not inside a longer word; overlaps merge; spans that cover more than 40 % of a text of 200 bytes or more are cut to the shortest ones up to the 40 % (the cut counts as a failure). Every occurrence of an accepted span becomes `[masked:CLASS]` (final, no placeholder in the vault). The class `internal` is for project code names, internal host names and customer, contract, ticket or employee numbers in prose. `on_failure` decides what a text does when the assist cannot check it (model error, timeout, broken answer, a span cover over 40 %, a text over 72,000 bytes of which only the first 72,000 are read, or no usable model in `roles.filter`): `"pass"` (default) lets it go on as the rules left it, and the unchecked items reach the main model; `"block"` refuses it the way a block rule does. Both count one failure in `stats.json` per text. The assist runs only with the privacy level `rules` or `pii` (with `"privacy": "off"` it is skipped even when a policy file sets it, and nothing is counted). Without a model in `roles.filter`, or with a Laertes family model there, it does nothing and `penelope privacy policy show` prints `assist: spans (inactive: no filter model)`. A first file that sets the mode wins and a later file cannot switch it off. Texts go to no model but the one in `roles.filter`; with a cloud model every guarded text is sent to it, so set a local model there if that is not allowed. `penelope privacy bench --assist spans --cloud` measures it (`--file core/tests/data/privacy/spans-hard.txt` is the hard set). `penelope privacy policy show`, `check FILE`, `test TEXT`. |
| `privacy_answers` | `true`, `false` | `true` sends every finished text block of a model through the filter. |
| `language` | `auto`, `en`, `de`, `es` | The language of the texts a person reads: schedule words of factories, credit notices of the Laertes server, `chat.md` of teams. `auto` follows `LC_ALL`, `LC_MESSAGES`, `LANG` (`de_DE.UTF-8` is German); any other language is English. Prompts for models and machine-read output stay English. |
| `auto_learn` | `true`, `false` | `true` lets the weaker model file rules and lessons after a turn. |
| `screencodec` | `command`, `hosts`, `images`, `args`, `desktop`, `desktop_input`, `input_cmd` | Path of `screencodec-mcp`, allowed hosts, picture folders (separated by `;` on Windows and `:` elsewhere), extra arguments. `desktop` is `off`, `ask` or `on`; `desktop_input` allows clicks; `input_cmd` names the pointer injector. `penelope input install` and `input enable` fill the last two. An empty `command` looks on the `PATH`. |
| `roles` | object | One model setting per role: `router`, `filter`, `judge`, `worker`, `condenser`. A role without a model runs on fixed rules. `penelope provider use NAME --role ROLE` writes one. |
| `notify` | `desktop`, `kinds` | `desktop` true shows a desktop notification for each event kind in `kinds` (default `factory_done`, `factory_failed`, `cluster_done`, `workflow_done`, `message`). See [`docs/INBOX.md`](INBOX.md). |
| `cursor` | `command`, `enabled` | `command` takes `{x}`, `{y}` and `{label}`; empty tries xdotool or ydotool. `enabled` false turns the pointer off. |
| `prices` | object | Dollars per million tokens: `{"model-name": [input, output]}`. The longest name that occurs in the model wins. A model without a price is marked `no price`, its calls are counted as `unpriced_calls`, and the report, the summary and the cost views of the app warn that the sum is too low. The built-in list is merged in, so a new price needs an entry only when it differs. |
| `monthly_budget_eur` | number | A monthly euro limit, default 0 (no limit). `/cost` shows spent and remaining. Set it with `/budget 20`. |
| `session_budget_eur` | number | A euro limit for every chat, default 0 (no limit). `/limit 2` sets it for one chat only, `/limit off` opens one chat. The limit counts the whole chat, also what it spent before a restart. A turn that ends at the limit keeps its finished tool rounds, so the chat goes on after the limit is raised. |
| `sandbox` | `off`, `bwrap` | `bwrap` runs every `run` through bubblewrap: read-only root, the working folder writable, private `/tmp`, no network. |
| `temp` | `ssd`, `ram` | Where temporary files of Penelope and of every command it starts go. `ssd` (default): when the system folder (`/tmp`) is a RAM disk, `TMPDIR` becomes `~/.cache/penelope/tmp`; a system folder on a disk stays as it is. Entries there that nobody touched for 3 days are removed, at most one cleanup a day. `ram`: the system folder when it is a RAM disk, else `/dev/shm/penelope-UID` (Linux only). Read from `~/.penelope/config.json` only, counts from the next start. `penelope temp ssd\|ram` or `/temp ssd\|ram` sets it. |
| `eur_per_usd` | number | The rate for the cost report, default 0.92. |
| `global_memory` | path | The shared memory. Empty means `~/.penelope/global-memory`. |
| `plugin_dirs` | list | Folders that `plugin import` scans. Empty means the folders of Claude, Codex, Cursor, OpenCode and `~/.penelope/plugins`. |
| `plugin_home` | path | Where `plugin install` clones a plugin, default `~/.penelope/plugins`. The model tool `plugin_install` (an install from a chat; in `penelope ask` and `chat --plain` on a terminal it asks y/N, default No; without a terminal it refuses and names `penelope plugin install TARGET`) and `/plugins install` use the same folder: a plugin folder is global, whatever project the chat runs in. Only the entry in `plugins.json` follows the root of the running chat. `.incoming-*` staging folders in it that a killed install left are removed after one hour, at the next install and at the start of every `penelope plugin` command. |
| `clipboard` | `read`, `write` | Shell commands for the clipboard when no wl-clipboard, xclip or pbcopy is installed. Text goes in through stdin. |
| `mode` | `auto`, `manual`, `safe`, `plan`, `review`, `privacy`, `power` | The preset shown in the footer when it is not `auto`. `penelope mode NAME` writes the fields. |
| `modes` | `default`, and per mode `chat`, `work`, `agents`, `code`: `model`, `effort`, `tools`, `route` | The work modes. Each mode sets the tools, the model, the effort and the cost route of a chat. `/mode NAME` and Shift+Tab switch, `hand_off` and `/send` give a task to another mode. See [`docs/MODES.md`](MODES.md). |
| `agent_verify` | true, false | Adds the judge step to an agent unless the `$` call says otherwise. |
| `auto_skills` | true, false | After a turn Penelope weighs a skill, a workflow or a factory (signals: a new language, an accepted iteration, the third repeat, a struggle of 3 failed calls and 2 corrections) and patches a skill that a repeat matches. Off switches all of it off. |
| `suggest_builds` | true, false | The offer after such a turn: one question in the chat and one `build_suggestion` line in the inbox, at most one per turn. "build it" or `penelope skills yes ID` builds it, "no thanks" or `penelope skills no ID` declines it for good. Off: no offers. |
| `suggest_factories` | true, false | Off drops the factory kind from the offers. |
| `update` | `url`, `channel`, `public_key` | The updater. No server yet; see [`docs/AUTOUPDATE.md`](AUTOUPDATE.md). |

The safe list holds 25 programs such as `ls`, `cat`, `grep`, `git` and `cargo`. `git`, `cargo`, `npm`, `node`,
`python3` and `rustc` pass with read-only or build subcommands only. A command with `|`, `;`, `&&`, `>` or `sudo`
always asks.

`.penelope/plugins.json` holds one entry per plugin with `"allow": true` or `false`. A folder `.strix` or `.kate` of
a version before 0.5.0 is renamed to `.penelope` on the first start.
