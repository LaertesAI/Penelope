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
| One index line | id, kind, first 60 characters, author | about 20 |
| Board cap | 200 live entries | index 4.000, never loaded whole |
| Prompt of every part | header with count plus 12 index lines (pinned first, then newest) | about 300 |
| One `board_read` | at most 5 entries | at most 500 |
| Typical part | prompt plus 2 reads | about 1.300 |
| Cluster with 5 parts | | about 6.500 |
| Consolidation every 72 hours | at most 200 entries, deterministic, no model | 0 |

At 200 entries the oldest unpinned entry that was never read leaves the board first. A full board therefore costs every part 300 tokens, the same as an empty one with 12 lines.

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
   - Kept: pinned entries, `decision` and `fact` entries read by at least 2 parts, and unresolved `question` entries.
   - Kept entries become notes in long-term memory under `Memory::auto_path`, grouped by cluster or session, with the refs preserved.
   - L3 entries go only into local memory and keep their level, so `memory_find` without `--allow-person` does not return them.
   - Everything else is dropped. The board file is archived as `board-<date>.jsonl.gz` for 7 days, then deleted.
4. The board starts empty.

## Settings

`board.ttl_hours` (72), `board.max_entries` (200), `board.prompt_lines` (12), `board.enabled` (true). Each setting lives in `config.json` and can be overridden per cluster profile.

## CLI

`penelope board` (index), `penelope board show ID`, `penelope board consolidate [--dry-run]`, `penelope board wipe` (asks for confirmation).

## Measure before calling it better

Hand the same 10 cluster tasks over once with the current neighbour notes and once with the board. Count facts the last part needs but lacks (from a fixed list per task), the input tokens per part and the pass rate. The board stays default-on only if lost facts drop by at least 30 % and tokens per part rise by under 2.000.
