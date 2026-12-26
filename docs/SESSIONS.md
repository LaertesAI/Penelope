# Sessions

A session is one conversation. `.penelope/sessions.json` holds the list (at most 200 entries, the oldest unpinned one
goes first). The transcript of what the interface showed lies in `sessions/ID.json`; the messages of a session through
an HTTP endpoint lie in `sessions/ID.history.json`. The claude command keeps the messages of its own sessions itself.

## Entry

```json
{"id": "api-1796040000123456789-4242", "title": "Release plan", "dir": "/work/app", "started": 1796040000, "last": 1796043600,
 "turns": 4, "in": 12000, "out": 900, "eur": 0.31, "mode": "code", "archived": false, "pinned": false, "fork_of": "api-..."}
```

`title` starts as the first request, cut to 70 characters, and `rename` replaces it. `eur` adds up the euro each turn
cost, measured as the change of the euro total of the folder during the turn (a cluster running at the same time
counts too). `mode` is the work mode of the chat. `fork_of` is set on a fork only.

## Search

`penelope sessions search WORDS` ranks the stored conversations with BM25 over an inverted index
(`.penelope/session-index.json`). Only what the person typed and what Penelope answered is indexed. `memory_find` shows
the best sessions after the notes, as pointers with the id `s:SESSION`, level 3. Details: [`TASKS.md`](TASKS.md).

## For a front end

```
sessions::list_json(ctx, include_archived) -> {"sessions": [{id, title, created, updated, turns, cost_eur, archived, pinned, mode}], "archived": n}
sessions::rename(ctx, id, title) -> Result<(), String>
sessions::archive(ctx, id, on) -> Result<(), String>
sessions::pin(ctx, id, on) -> Result<(), String>
sessions::fork(ctx, id) -> Result<String, String>                 the new id
sessions::delete(ctx, id) -> bool
sessions::edit_last_user(ctx, id, new_text) -> Result<(), String>
sessions::all(ctx) -> Vec<Value>                                  every entry, oldest first by start
```

`list_json` puts pinned sessions first, then the newest by `updated`. `created` is `started`, `updated` is `last`;
both are seconds since 1970. `archived` counts the archived sessions whether or not they are listed.

- `rename` keeps one line of at most 120 characters and refuses an empty name.
- `archive` hides a session from `list_json(false)` and from `penelope sessions`; nothing is deleted.
- `pin` keeps a session at the top of the list, and the last one the list of 200 drops.
- `fork` copies the entry, the transcript and the history of an endpoint session. The title becomes `OLD (fork)`; the
  copy is neither archived nor pinned and its cost starts at 0. A fork of a tainted session stays tainted (the taint
  file is copied). A session of the claude command has no history that Penelope can copy: its fork would be a blank
  chat, so it is refused.
- `delete` removes the entry, the transcript, the history, the undo records of the session (the checkpoints of its file
  changes; the files stay as they are) and its taint file. An id that is no stored session returns false and removes
  nothing.
- `edit_last_user` prepares the edit of the last message of the person. The transcript is cut after that message, which
  now shows the new text. The history of an endpoint session is cut before that message, because the next turn adds
  the new text itself, but only when its last message of the person is the one the transcript ends with: a failed turn
  is in the transcript and not in the history, and the cut would remove the turn before it. The turn count falls by one
  when the history was cut. The front end then runs the turn with the new text. A session of the claude command has no
  history to cut and is refused; fork it instead.

## Subsessions

A session stores `parent` (the id of the calling session) and `child_kind` (`hand_off` or `suggested`). Sessions
without them behave as before.

- A sub-session of `hand_off` gets its parent when its turn is recorded, so it shows up in the list only then. A
  person who starts a `subsession` card gets one too. Its result goes back to the parent as before.
- At most 3 levels. A link to itself, a loop or a fourth level is refused; a fourth level hangs under the nearest
  ancestor with room.
- Deleting a parent (also by the cap of 200) moves its children up one level, or makes them normal sessions.
- Archiving a parent keeps the stored link. Its children show one level up until it is back.
- `list_json` rows carry `parent` (the nearest listed ancestor, else "") and `child_kind`. `penelope sessions`
  indents children.

## Suggestions

The model offers a follow-up with `suggest` (title, prompt, why, kind `subsession`, `next_step` or `task`). At most
3 are open per session, and a title is offered once. The cards are stored under `suggest/` next to the sessions.

A card starts nothing. Only the person starts one: the button in the app, or `/suggest N` in `penelope chat`
(`/suggest drop N` dismisses it). `suggest::take` refuses inside a tool call and in the environment of a sub-session,
and piped input cannot start a card. A subsession takes the mode and the taint of its parent, never more.

## Command line

```
penelope sessions                        stored sessions, newest first; pinned and archived ones are marked
penelope sessions --all                  with the archived ones
penelope sessions rename ID TITLE
penelope sessions archive ID | unarchive ID
penelope sessions pin ID | unpin ID
penelope sessions fork ID
penelope sessions delete ID --yes        without --yes nothing is deleted
penelope sessions export FILE.zip [ID ...] [--folder DIR ...]
penelope sessions import FILE.zip [--project NAME] [--folder DIR]
```

`ID` is a full id, the start of an id that only one session has, or `#N` for line N of the list (`#3`). Two sessions with
the same start are an error that lists them; a bare number is the start of an id. The numbers do not change when
archived sessions are hidden. `penelope chat --resume N` takes the plain number and opens the newest match.

## Another computer, another account

`export` writes the chats of a project into one ZIP: the entry, what the window showed, the messages the model goes on
from, the plan and the pictures a chat names. `--folder` takes other project folders, several times. Secrets are masked,
the home folder is written as `~` and the project folder as `⟦project⟧`. Logins, keys, the vault, the settings and the
cost book are never in the file. Runs of programs stay out.

`import` reads the chats of one project of the file into the current folder or into `--folder DIR`. A chat that is there
already is brought up to date when the file goes on from it. It stays when it is further on this computer. When both went
on in different ways, the one of the file comes in as a second chat. A chat of the `claude` command has its messages in
that command, so on the other computer it goes on from its text, under an id that starts with `api-`.

The file counts as text from outside: system messages, unknown fields and the check commands of a plan are dropped, and the
chat is marked like one that read a web page (`gates`).

Messages between sessions are in [`INBOX.md`](INBOX.md).
