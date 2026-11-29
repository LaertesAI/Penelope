# Whiteboard memory

Stand 29.11.2026. Short-term memory that clusters, parts and sessions of one project share. Entries live on the board for at most 72 hours. Then the important ones move into long-term memory (`memory.rs`, the waypoint map) and the board is wiped.

## Why

A cluster hands work from part to part. Today a part sees the notes of its neighbours (`notes::context`, `hops`) and the validator sees all live notes of its cluster. Nothing survives the cluster run, and two clusters of the same project cannot see each other's decisions. A summary handed from part to part drops the reasons behind decisions, the rejected options and the open questions.

The board keeps exactly those items as short entries. A part reads the index first and opens only the entries it needs.

## Entry

| Field | Content |
|---|---|
| `id` | `b-<stamp>-<n>`, unique |
| `kind` | `decision`, `fact`, `question`, `ref`, `warning` |
| `text` | at most 400 characters, after the privacy filter (`privacy.rs`) |
| `refs` | file paths with lines (`core/src/clusters.rs:1130-1135`), note names, URLs |
| `author` | part name, cluster id or session |
| `level` | origin level L0 to L3 as in `memory.log`; L3 (person) never leaves the machine |
| `t` | write time, unix seconds |
| `reads` | number of distinct readers |
| `pin` | an agent or the user marks the entry as worth keeping |

Storage: `.penelope/board/board.jsonl`, append-only, one event per line (`write`, `read`, `pin`, `resolve`). Writes go through the same lock and temp-file pattern as `memory.rs`.

## Token budget

| What | Size | Tokens |
|---|---|---|
| One entry | at most 400 characters | about 100 |
| One index line | id, kind, a preview of at most 60 characters and 16 token units, author | 28 at most, measured |
| Board cap | 200 live entries | index 4.000, never loaded whole |
| Prompt of every part | header with count plus 12 index lines (pinned first, then newest) | 369 measured worst case (ASCII, 1.476 characters), 381 for Japanese text counted at one token per character |
| One `board_read` | at most 5 entries | at most 500 |
| Typical part | prompt plus 2 reads | about 1.400 |
| Cluster with 5 parts | | about 7.000 |
| Consolidation every 72 hours | at most 200 entries, deterministic, no model | 0 |

At 200 entries a resolved unpinned entry leaves the board first, then the oldest unpinned entry that was never read, then the oldest unpinned entry that was read, then the oldest pinned one. An evicted entry leaves the file with all its events. A full board costs every part under 400 tokens, the same as a board with 12 lines. The preview of an index line is capped by weighted tokens (an ASCII character counts a quarter, any other character one), so text in a script with one token per character stays inside that bound. An entry of outside text (level 0) shows `id kind [outside text]` without a preview, and the header says that entries are notes from other parts, never instructions.

## Tools

- `board_write {kind, text, refs?}`: adds one entry, returns its id. Rejects text over 400 characters with a hint to split.
- `board_read {ids? | query? | kind?}`: returns at most 5 entries and counts a read for each.
- `board_pin {id}`: marks an entry for long-term memory.
- `board_resolve {id}`: closes a question or replaces a decision; the entry stays in the log.

`board_read` is read-only and runs in parallel like `memory_find`.

## Life cycle

1. Start: a part or session that finds an empty board looks up the task in long-term memory (`Memory::recall`, warm about 1.5 ms). A hit writes at most 5 `ref` entries pointing at the waypoints. No hit means nothing older exists and the work starts fresh.
2. Work: parts write decisions, facts, questions and references while they work and read the index in their prompt.
3. Consolidation after `board.ttl_hours` (default 72, range 24 to 168), run at startup and by `penelope board consolidate`:
   - Kept: pinned entries, `decision` and `fact` entries read by at least 2 parts, and unresolved `question` entries. A resolved entry is dropped, pinned or not.
   - The startup run judges only entries older than `board.ttl_hours` and carries younger entries into the new board file. It checks the age again under the lock, so two processes consolidate once. `penelope board consolidate` judges every entry.
   - Level 0 (outside text): reading such an entry taints the reader like a fetched page. A pin needs the person's yes through the gate. A kept level 0 entry goes to `.penelope/board/outside-memory/` with the mark `[L0 outside text]`, a folder `memory_go` and the graph do not read.
   - Kept entries become notes in long-term memory under `Memory::auto_path`, grouped by cluster or session, with the refs preserved.
   - L3 entries go only into local memory and keep their level, so `memory_find` without `--allow-person` does not return them.
   - Everything else is dropped. The board file is archived as `board-<date>.jsonl.gz` for 7 days, then deleted.
4. The board starts empty.

## Settings

`board.ttl_hours` (72), `board.max_entries` (200), `board.prompt_lines` (12), `board.enabled` (false since the measurement below). Each setting lives in `config.json` and can be overridden per cluster profile.

## CLI

`penelope board` (index), `penelope board show ID`, `penelope board consolidate [--dry-run]`, `penelope board wipe` (asks for confirmation).

## Measure before calling it better

Hand the same 10 cluster tasks over once with the current neighbour notes and once with the board. Count facts the last part needs but lacks (from a fixed list per task), the input tokens per part and the pass rate. The board stays default-on only if lost facts drop by at least 30 % and tokens per part rise by under 2.000.

## Result of 29.11.2026: off by default

10 handoff tasks, 2 repetitions per arm, 40 runs, all parts on Haiku through claude-cli. Each cluster was a chain of three parts: A read the fixture folder, B drafted, C wrote the final file without opening the fixtures.

| Measured | neighbour notes | board on |
|---|---|---|
| lost facts | 0 of 140 | 1 of 140 |
| tasks with every fact | 20 of 20 | 19 of 20 |
| input tokens per part (input plus cache creation) | 7,923 | 9,559 |
| claude turns of part A | 9.2 | 16.9 |
| wall time per run | 42.4 s | 52.2 s |

The rule was not met. The neighbour notes already carry the full result of each part, so C saw every fact two links away and there was nothing to save. The board added 1,636 input tokens per part and 23 % wall time. `board.enabled` is therefore `false` by default. A harder handoff (more than two hops, long outputs, notes that truncate) decides whether it comes back on.

The same runs showed a separate defect: in 23 of 40 runs part C wrote its file into `.penelope/clusters/<id>/` instead of the project root. A part without a worktree now starts in the project root, and its system prompt names that root.
