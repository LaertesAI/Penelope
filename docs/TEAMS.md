# Teams of agents

A team is a named list of at least two stored agents that share one chat. The chat is the only channel between agents: an agent outside a team has no tool that reaches another agent. The person creates teams; no tool does.

For the person the chat is a group chat like in a messenger: a message to the team gets one plain message of every member.

Code: `core/src/teams.rs` (records, chat line, reading, decoder), `core/src/agentchat.rs` (turns, wake, tools), CLI `penelope teams ...`.

## Files

```text
.penelope/teams/NAME.json            {"name", "members": [...], "created_by", "created_at"}
.penelope/teams/NAME/chat.krk        the raw chat, append-only, one line per message
.penelope/teams/NAME/chat.md         the readable view, written after every append, no model
.penelope/teams/NAME/cursors.json    {"reader": last number read}
.penelope/teams/NAME/translations.json   {"number": "sentence"} from `penelope teams translate`
.penelope/teams/NAME/chat.lock       the lock of the chat
```

`created_by` is `person`. Members must be stored, not archived agents. `penelope agents remove NAME` takes the agent out of its teams; a team that falls below two members is deleted.

## The chat line (a Kerkis variant)

```text
KRK:1|M:12|T:1796154905|F:alice|R:bob|K:ask|X:run the tests first?
```

| Key | Meaning |
|---|---|
| `KRK` | version, always `1` |
| `M` | number of the message in this chat, from 1, set by the harness under the lock |
| `T` | unix time in seconds, set by the harness |
| `F` | sender: a member name, or `session-` and 8 hex digits (a hash of the session id) for a session |
| `R` | receiver: a member name, `*` for everyone, or a `session-` label |
| `K` | kind: `ask`, `ans`, `info`, `done`, `block` |
| `X` | text, secrets masked by the privacy filter. From a tool of a model (`team_post`, `team_send`): at most 300 characters, whitespace collapsed to single spaces. A message the person typed: at most 4,000 characters with its line breaks. The closing text of a member turn: at most 1,200 characters with its line breaks, cut at a sentence when it is longer |

A `|` or `\` inside `X` is written `\|` or `\\` (the rule of `proof.rs`), a line break is written `\n`. An own name in front of the text (`alice: ...`, `**Alice:** ...`) is removed, because the line names its sender. The model never writes this line. `team_post` takes receiver, kind and text, and the harness adds `KRK`, `M`, `T` and `F`. The file holds at most 5,000 lines; then a post fails until the person archives it.

`done` sent to `*` or to a session ends the run. `block` says the sender cannot go on; sent to `*` or to a session it ends the run too (`"blocked": true` in the report). Both wait until every member that still owes the person an answer had its turn. The tool no longer offers `done`: a run ends on its own when nobody has a line to answer. The kind stays valid for chats from before 25 December 2026.

## A turn is a message

The closing text of a member turn is posted by the harness as `ans`. The member needs no `team_post` for it, so an answer costs one model request; before 25 December 2026 it cost two, and often a third line of kind `done`.

| What woke the member | Where its message goes |
|---|---|
| a line of the person | to everyone (`*`) |
| an `ask` of another member | to that member |
| any other line | to everyone, which wakes nobody |

A member that wrote its message with `team_post` during the turn (to the person or to everyone, no question) gets no second one. A closing text without a letter, such as `-`, is not posted.

Small talk and short questions of the person ("Hallo, wie geht es euch?") run all members at the same time. A message that asks for work goes from member to member: the second one reads what the first one did, so two members do not change the same file. The check is a fixed word list plus the intent check of the router (`is_talk` in `agentchat.rs`), no model; in doubt a message counts as work.

A greeting or a thanks (at most 10 words, a fixed list in three languages) takes the `weak` model of the `claude` command for a Blob whose model choice is automatic. Measured on 25 December 2026 with three Blobs and "Hallo wie geht es euch", list prices: before 16.0 s, 0.130 EUR and four lines (one run), after 3.1 s, 0.017 EUR and three messages (mean of two runs).

## Tools

| Tool | Who has it | What it does |
|---|---|---|
| `team_post(to, kind?, text, team?)` | an agent that is in a team | writes one line to another member during a turn; answers `M:12` |
| `team_read(team?, n?)` | an agent in a team; every session | the lines after the reader's last read that are for the reader or for `*`, at most `n` (default 12, at most 30); moves the cursor |
| `team_send(team, text, to?, kind?)` | sessions in chat, code, work and agents mode | writes one line with `F:session-<hash>`; `to` defaults to `*`, `kind` to `ask`; wakes the members |
| `agent_send(name, text)` | sessions | puts a message in the inbox of one agent and wakes it |
| `agent_replies(name?)` | sessions | the answers of agents to this session since its last read |
| `agent_create(...)` | sessions and factory runs | stores a new agent, see `AGENTS.md` |
| `agent_note(text, mode?)` | agents | writes the agent's own memory file |

An agent has no `agent_send`, `team_send`, `agent_replies` or `agent_create`; an agent outside a team has no `team_post` and no `team_read`. A session has no `team_post`. The lists the model sees (`mcp::tool_specs_for`) leave the tool out, and the handler refuses a call by name as well.

`team_read` returns the short form, one line per message, without version, number, time and receiver:

```text
bob ans: yes. lexer.rs only. you parser.rs
bob done *: fixed parser.rs:88. tests 42/42
+3 more
```

`from kind: text`; ` *` after the kind when the line is for everyone; `+N more` when more lines wait. `none` when nothing is new.

## Waking the members

Nothing polls. A line wakes the members it names:

- `team_send` (a session) and `penelope teams send` start `penelope teams pump NAME` in the background.
- `pump` gives each member with unread lines one turn, round after round (at most 6 rounds, `--rounds N`), until nobody has unread lines, a member posts `done` or `block` to `*` or to a session, or the rounds are used up.
- A line of the person wakes, a line to one member wakes, a question (`ask`) of a member to `*` wakes. An `ans`, `info`, `done` or `block` of a member to `*` is read at the next turn and starts none.
- The harness reads the unread lines for the member and puts them in its message (`Team NAME, new lines for you: ...`), so the member needs no tool call to read them. `team_read` stays for lines beyond the first 12.
- `penelope teams run NAME TEXT` posts the task as `session-cli` and runs the pump in the foreground; it prints the tokens and the cost of every turn.

Setting `agents.wake: false` stops every background wake; messages then wait for `teams pump` or `agents chat NAME --inbox`. A turn waits for the running turn of the same agent (one live turn per agent, a lock in `agents/NAME/turn.lock`). One pump runs per team (`teams/NAME/pump.lock`): a second `pump` returns `"busy": true` at once, and the running pump looks for new lines once more before it ends, so a line written meanwhile is not lost. `teams run` waits for a running pump (up to 10 minutes). Both locks are taken under a short file lock, so two processes that find a stale lock cannot both take it; a dead holder is found by its process id on Linux, macOS (`kill -0`) and Windows (`tasklist`).

## What a model cannot do to a chat

- `.penelope/teams/` and `.penelope/agents/` (chat.krk, chat.md, cursors, inbox, replies, history, memory) are protected like `agents.json`: `write`, `edit`, `unzip` and the file tools of an MCP server refuse them, and `run` and `job_start` refuse a command that names them. A model cannot write a line "from" another agent or a session.
- `penelope agents chat|desktop|remove|...` and `penelope teams send|run|pump|...` are refused in a command of a model (only `list`, `show` and `log` pass): `agents chat` runs its text as the person's own, `teams send` writes as `session-cli`. The check is best effort like the others; the shell policy is the border.
- A `read`, `outline`, `json_query` or `grep` of these folders has origin level 0: chat.md is decoder output of model text, not project text.
- The wake children (`teams pump`, `agents chat --inbox`) start without `PENELOPE_ACTOR`, `PENELOPE_SESSION`, `PENELOPE_FACTORY_RUN` and the other actor variables, as plain sessions. Each member turn then enters its own agent actor. The environment can lower an actor (to an agent or a factory) and never names a person.

## Origin level and the gates

Team lines are model output. `team_read` and `agent_replies` have origin level 0 in `gates.rs`, the level of a web page. A session or an agent that read a line is tainted: `run` outside the read-only list, `write` outside the project, `http_request` with a body, `memory_note`, `agent_create`, `agent_send` and `team_send` need the person's yes, or run as a dry run when nobody can answer (`DRY RUN. E:TaintedSink ...`). The lines that the pump puts into a member's message taint that member the same way (`team chat NAME`), and the taint is stored under the agent's session id, so it lasts for the whole conversation. A message from a session that was tainted taints the receiving agent.

`team_post` is not gated: a tainted agent still answers its team. `agent_note` is gated as a memory write.

## How the chat is shown

Penelope Desktop and the web console draw `chat.krk` as bubbles: the person on the right, each member on the left with its Blob, the time in the bubble, a line between two days, dots for a member that is writing. They show no kind word. `teams::chat_view` (core) and `messages` in `ui/team-chat.js` (window) leave out a `done` right after an answer of the same sender when it names no number and no path; chats from before 25 December 2026 have one after each answer. The line stays in the file.

## The readable view

`chat.md` is made by a fixed local decoder after every append, with no model and no network. One line per message:

```text
**2026-12-01 19:55** · alice → bob · Info · Fix parser tests pass.
```

Time is UTC. Names are the stored names; `*` reads `alle`. The kind is a German word: `ask` Frage, `ans` Antwort, `info` Info, `done` Fertig, `block` Blockiert.

Decoder rules for the text:

| Input | Output | Rule |
|---|---|---|
| `fix.parser.tests.pass` | `Fix parser tests pass.` | a run without spaces, split at `.`, `_`, `-`, `;`, `,`, `:` (3 or more pieces, or 2 around a dot) |
| `readTheFileAndFixIt` | `Read The File And Fix It.` | camel case with 3 or more words |
| `ihavefixedtheparser` | `I have fixed the parser.` | lower case letters only: the split with the fewest words from a built-in list of about 590 words |
| `pls chk the cfg in src/main.rs` | `please check the configuration in src/main.rs` | abbreviations of the table below, whole words only |
| `fix.parser.tests.pass` inside a sentence | the dots become spaces | a token of 3 or more dotted words |

Kept as written: paths (`/`), addresses (`@`, `://`), file names with a known extension (`main.rs`, `Cargo.toml`), version numbers, text with spaces and no abbreviations.

A text is marked, not guessed, when no rule reads it: a long run whose pieces are mostly no known words (`t7x9q2k8m4zz`, base64), or a token of more than 40 characters. The line then reads `⚠ nicht lesbar, Rohtext: ...` with the raw text, and the raw line stays in `chat.krk`.

`penelope teams translate NAME` shows how many lines are marked and what a translation costs (a token estimate and the weaker model). `penelope teams translate NAME --yes` sends only those lines to the weaker model, stores the sentences in `translations.json` and renders again. Nothing else in the team chat ever calls a model.

Abbreviations: ack acknowledged, asap as soon as possible, blk blocked, cb callback, cfg configuration, chk check, ci continuous integration, cmd command, ctx context, dbg debug, dep dependency, deps dependencies, dir directory, env environment, eta estimated time of arrival, err error, fn function, impl implementation, init initialize, lgtm looks good to me, msg message, nack not acknowledged, params parameters, pls please, pr pull request, ptr pointer, rdy ready, ref reference, repo repository, req request, res response, ret return, src source, tbd to be decided, thx thanks, tmp temporary, upd update, wip work in progress, wrt with respect to.

## Tokens

Measured with `penelope teams measure --real` on `deepseek-v4.1-flash` through OpenCode Go: the endpoint counts three one-token requests (a placeholder, the compact lines, the prose) and the difference of `prompt_tokens` is the text. The sample is one exchange of 10 messages between two agents that fix a failing test (`teams::sample_exchange`).

| Form | Characters | Tokens | Per message |
|---|---|---|---|
| plain prose with `name:` prefix | 1,137 | 306 | 30.6 |
| `team_read` form (`from kind: text`) | 390 | 134 | 13.4 |
| first design of the read form (`M:1\|F:alice\|R:bob\|K:ask\|X:...`) | 545 | 282 | 28.2 |

The first design cost 28 tokens per message because every key and every `|` is a token. The reader therefore gets the short form, and only `chat.krk` keeps the keys. The short form needs 2.3 times fewer tokens than prose on this sample; the saving comes from leaving out greetings and filler (the text is written telegraphic by instruction) and from leaving out numbers, times and receivers.

A team costs far more than its chat lines. Every model request of a turn carries the system prompt and the schema of every tool: about 13,500 input tokens for the full tool list of the lead role. In the end-to-end run below the chat lines were about 100 of 46,500 tokens (0.2 %). A turn that a message starts (a team pump or the inbox) therefore gets a lean tool set by default (`agentchat::LEAN_TOOLS`: read, grep, edit, write, run, team_post, team_read, agent_note); the turn the person types keeps every tool. `agents.tools` (a list of tool names in `config.json`) replaces the set for every turn, and `["*"]` gives message turns the full list again.

End-to-end run, 1 December 2026, two agents (role lead, `deepseek-v4.1-flash` via OpenCode Go, effort low) fix two bugs in `calc.py` through the team chat, `penelope teams run duo "..."`:

| Setup | Turns | Tokens in / out | List price |
|---|---|---|---|
| full tool list | alice 105,160 / 800, bob 84,066 / 883 | 189,226 / 1,683 | 0.0270 EUR |
| `agents.tools` with 8 tools | alice 21,354 / 567, bob 23,790 / 788 | 45,144 / 1,355 | 0.0070 EUR |

The same task after the lean default became the default (1 December 2026, `deepseek-v4.1-flash` via OpenCode Go, `max_steps` 8, `penelope cost` of the project; alice used all 8 rounds in both runs, bob answered and posted `done`):

| Setup | Requests | Tokens in / out | List price |
|---|---|---|---|
| `agents.tools: ["*"]` (the old default) | 2 turns | 229,275 / 2,038 | 0.0328 EUR |
| lean default | 2 turns | 27,105 / 1,328 | 0.0045 EUR |

That is 8.5 times fewer input tokens. The earlier table was one run of another day; the model answers differ from run to run, the schema share does not.

The EUR figure is a list price computed from the price table, not a payment. Both agents read the lines in their message, edited or read `calc.py`, and posted `done`. Both reported that `run` was refused: the lines they had read tainted them, and nobody could answer a yes. That is the gate working as designed.

## Commands

```text
penelope teams new NAME --members a,b
penelope teams list | show NAME | rm NAME | add NAME AGENT | remove NAME AGENT
penelope teams log NAME                  the readable chat.md
penelope teams send NAME [--to AGENT] [--kind K] [--no-wake] TEXT
penelope teams run NAME TEXT [--rounds N]
penelope teams pump NAME [--rounds N]
penelope teams translate NAME [--yes]
penelope teams measure [--real]
```

In the terminal interface: `/teams` lists the teams, `/team NAME` shows the readable chat.

## For the desktop

`teams::list_json(ctx)` gives `{"teams": [{"name", "members", "created_by", "created_at", "messages", "chat_md"}]}`; `teams::show_json(ctx, name)` adds `chat_krk`. `teams::create(ctx, name, &members, "person")`, `add_member`, `remove_member` and `delete` change a team. `teams::read_lines(ctx, name)` returns the parsed lines (`Line {id, t, from, to, kind, text}`) and `teams::render_line(&line, None)` one markdown line. The file `chat.md` can be shown as it is. `agentchat::pump_team(ctx, name, rounds, cancel, say)` runs the members and returns `{team, rounds, turns: [{agent, tokens_in, tokens_out, eur}], tokens_in, tokens_out, eur, done, new_lines, chat_md}`.
