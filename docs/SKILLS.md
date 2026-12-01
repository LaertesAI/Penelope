# Skills: when they are written, found and removed

A skill is a Markdown file `.penelope/skills/NAME/SKILL.md` in the Claude Code format. Three modules look after it.

## Writing (`skillworth.rs`)

A skill costs index space in every turn. Only three signals write one, and the signal goes into the front matter:

| Signal | Condition | Name |
|---|---|---|
| `language` | A language or framework the project did not hold at the start of the session, in a turn with 3 or more working calls | `<language>-<project>` |
| `accepted` | 4 or more turns of one session on the same files or topic, then a short positive reply | `<topic>-<project>`, for example `ui-creation-laertes` |
| `repeat` | The same request for the third time (`repeats.rs`) | `<request words>-<project>` |

Front matter keys: `signal`, `signal_detail`, `sessions`, `created`, `project`, `topic`. Nothing else writes a skill; the
tool `skill_new` is refused unless `skills.allow_skill_new` is true.

When a later turn matches an existing skill at the load threshold, the skill is patched: working calls it does not hold
are added under `## Added DATE` (at most 8 per turn), and `.changes.json` records what and why. A locked skill is not patched.

## Finding (`skilluse.rs`)

At the first request of a session the request is scored against every skill: 3 per word in the name or project, 2 for the
topic, 1 for the description, divided by 3 times the word count. A `memory_find` note about the skill can raise the score.

| Score | Action |
|---|---|
| `skills.load_without_asking` (0.6) or more | load, say so in one line |
| `skills.ask_from` (0.2) up to that | ask once ("Ja, nutzen" first from the middle of the band), only when a dialog can answer |
| below 0.2 | nothing |

0.6 is a guess. It needs a series: sessions with a labelled correct skill, then the share of wrong loads and missed loads
per threshold. An `unproven` skill is never loaded without asking.

## Care (`skillcare.rs`)

| Idle days | State |
|---|---|
| 30 | `stale`, still in the index |
| 45 | moved to `.penelope/skills/.archive/`, out of the index |
| 90 in the archive | deleted, one line in `.care.log` |

Pinned skills are never archived or deleted. The care run happens at the first request of a session, at most once a day,
and with `penelope skills care [--dry-run]`. A use is a loaded body: the tool `skill` or the lookup.

## Proof

`skillcare::verdict`: a skill is kept when the run with it passed and needed fewer tool calls or fewer tokens than the run
without it. Otherwise it is `unproven`. `penelope skills prove NAME --with RUN_ID --without RUN_ID` compares two eval runs by
tokens (the run record has no call count).

## Beleg

`penelope skills why NAME` prints the signal, the sessions, the date, the project and the use count.
`skillcare::overview_json` returns the same as JSON for the desktop.

## Safety

- A tainted session (fetched pages, web text) writes and patches no skill and records no turn (`observe` takes the taint).
- A skill is patched only on a signal (the third identical request, an accepted iteration), never because a turn matches it.
- A skill whose front matter has `taint:` is offered, never loaded without asking. The loaded text goes into the prompt as stored notes, not as an instruction.
- A skill without a usage file (written by hand) is archived but never deleted until it has been used once.
- `.work.json` is written under `.work.lock` through a temporary file and a rename, with the turns kept per session.
- The mode `agents` lists `skill_new`; with `skills.allow_skill_new` false the tool answers with a refusal that tells the model to keep the procedure in its answer or a memory note.
