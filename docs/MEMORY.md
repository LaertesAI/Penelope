# Memory: speed, quality, availability

Measured on 2026-11-28 with `cli/tests/data/memory_bench.py` against synthetic stores. No model is called. The owner's real memory is never read.

## Tokens per lookup (1.12.2026)

What a model pays in tokens when it reads memory, before and after the memory map (`core/src/mapdb.rs`). Tokens are characters divided by 4, rounded up, the estimate of `core/src/timing.rs`; a real tokenizer differs by 10 to 30 percent but the same way before and after. No model is called.

### Store and questions

`cli/tests/data/memory_tokens_bench.py` builds 300 waypoints in 15 domains, 2,000 notes (60 of them facts with a unique value), 12 shared rules, 28 tool lessons (8 written as near duplicates of others) and 5 Kerkis logs of 100 entries (12 facts). 82 questions: 60 about a note fact (kind A uses the words of the note, B names the attribute with a synonym, C gives topic and attribute without the domain, so the topic matches 15 waypoints), 12 about a log fact, 10 that nothing answers. A hit means the answer value is in the output. "Flow" is what a model does: `memory_find`, then `memory_go` on the first waypoint when the find line does not hold the answer.

```
python3 cli/tests/data/memory_tokens_bench.py --old OLD_BIN --new NEW_BIN --dir /abs/path/store --json result.json
```

### Result

| per question, 82 questions | tokens mean | tokens p95 | hit A / B / C (note facts) | hit, log facts | answer to the 10 unanswerable | latency p50 / p95 ms (CLI process) |
|---|---|---|---|---|---|---|
| `memory_go` before | 258 | 348 | 1.00 / 1.00 / 0.40 | 0.00 | 10 of 10 return notes | 4.7 / 5.8 |
| `memory_find` before | 339 | 412 | 0.95 / 0.10 / 0.80 | 0.00 | 1 of 10 | 16.1 / 17.8 |
| find, then go, before | 421 | 707 | 1.00 / 1.00 / 0.90 | 0.00 | 1 of 10 | 16.7 / 21.8 |
| `memory lookup` after, budget 160 (default) | 77 | 160 | 1.00 / 1.00 / 0.95 | 1.00 | 1 of 10 | 5.2 / 7.4 |
| `memory lookup`, budget 80 | 50 | 82 | 1.00 / 1.00 / 0.90 | 1.00 | 1 of 10 | 4.7 / 5.7 |
| `memory lookup`, budget 320 | 89 | 216 | 1.00 / 1.00 / 0.95 | 1.00 | 1 of 10 | 5.2 / 6.3 |

Against the flow a model follows today, a default lookup uses 82 percent fewer tokens (421 to 77) and finds more facts: the old flow cannot reach cluster logs from the built-in tools, and kind C drops from 0.90 to 0.95. Against the single call `memory_go` it is 70 percent fewer (258 to 77). The one false answer to an unanswerable question is a line that shares two common words with the question; the old `memory_go` returns notes for every question.

Kerkis server, 12 log questions, tokens per answer: `memory_find` (JSON pointers) plus `memory_get` 601, compact `memory_find` 38 (94 percent fewer), hit 1.00 both. Warm latency of the compact call is 2.3 ms against 0.2 ms for the cached graph: the map compares the file stamps at the start of every call.

Memory text of a prompt (`penelope memory block`; 9 requests, lessons, area list, standing rules, notes for the request): 673 tokens mean (759 max) before, 338 (454 max) after, a drop of 50 percent. Without any hit, a prompt carries 540 tokens before and 254 after (53 percent fewer). The new tool costs 118 tokens of description and schema in the tool list; `memory_go` costs 89 and `memory_find` 109, and both stay.

At scale (`memory_bench.py` stores, one question): 10,000 notes, warm lookup 12 ms against 109 ms for `memory find`; 50,000 notes, 44 ms against 598 ms. The first lookup builds the map once: 52 ms at 2,500 rows, 0.37 s at 10,000 notes, 1.9 s at 50,000. A `memory note` costs 3.5 to 5.1 ms at 1,000 notes, 16 to 24 ms at 10,000, 75 to 105 ms at 50,000 (the map update). The database is 1.0 MB for the 2,500-row store, 8.3 MB at 10,000 notes, 40 MB at 50,000.

Not remeasured: the whiteboard index (369 tokens worst case, [`WHITEBOARD.md`](WHITEBOARD.md)); it is off by default and was left unchanged.

### What was wrong before

1. A prompt carried 540 tokens of memory in every turn without a hit: 900 characters of tool lessons (near duplicates are not caught: the bench store has 8 among 28) and 14 lines `id (n notes) · memory_go "id"`, written out per area.
2. A turn with a request added up to 1,600 characters (about 400 tokens) from the walk plus the whole shared memory, whether or not a note answered. The walk ends at the first waypoint whose words win, so a question that names the topic but not the domain gets 5 to 8 unrelated lines.
3. The memory lines sat after the lines that depend on the request (skills, hooks), so a change in the request moved the cacheable prefix.
4. `memory_find` answers 8 pointers of 40 to 50 tokens each (id, title, line, path, level, scope, score, read hint); the Kerkis server answers the same as JSON with `_meta` per row (about 600 tokens for one question after the `memory_get`).
5. `memory_go` and `memory_find` cannot find a log entry from the notes tools, and `memory_go` returns notes for a question nothing answers.

Not broken: the privacy rule. Notes are level 3, a default export leaves them out, the Kerkis server points at them only with `--allow-person`, and `penelope memory find` (the person's own command) shows them. The new compact calls keep this: the level filter is inside the SQL query, a test checks it for the Kerkis server with and without the flag, and `open` refuses a level 3 line without the flag.

### Method

The map is one SQLite file per memory folder (`memory/index.db`, `global-memory/index.db`). SQLite is chosen over a JSON or binary file because it updates one waypoint without rewriting the rest, several processes can write it (WAL, 5 s busy timeout), FTS5 gives bm25 ranking and prefix search, and the build is bundled (`rusqlite` with the `bundled` feature; it adds the C build of SQLite and 1.9 MB to the release binary, 21.7 to 23.6 MB).

- One row per note line and per cluster log entry: waypoint, line number, level, size in tokens, time. The words live in an FTS5 table with the columns waypoint path and text. Notes are level 3; a log entry has the `L` of its line.
- The note files and the logs stay the source of truth. At the start of every lookup the map compares the (mtime, size) of each note file and the length of each log and reads only what changed (a log is read from its old end). `memory note`, `forget` and `unravel` update it too. `penelope memory reindex` rebuilds it.
- Ranking: candidates by FTS5 bm25 (path weighted 3 against text 1, words of 5 letters or more match by their first 5 letters), then each candidate scores the share of the idf weight of the known query words that it holds. A word in the waypoint path counts 1.5 times. A word that occurs nowhere in the store is dropped, so a synonym that no note uses does not lower the score. Hits under 70 percent of the best score or under 0.33 are cut. Ties go by bm25, newer, handle. The same store gives the same answer.
- Output: hits grouped by waypoint, `rust/errors: 2 text | 5 text`, handles `wp#N`, `g:wp#N` (shared), `c:CLUSTER:LINE`. The first two hits carry their line (200 characters), the others a key of 56 characters; a hit shrinks to its handle when the budget is short, and what does not fit is counted (`+3 more`). `open` returns the whole line.
- Tools: built-in `memory_lookup {query, budget, open}`, `penelope memory lookup [--budget N] QUERY`, `penelope memory open HANDLE...`, Kerkis `memory_find {compact: true, budget}`. The old commands and their output did not change.
- Prompt: `context::memory_digest` is one line of area counts plus up to 450 characters of deduplicated lessons, first in the dynamic part so the same store gives the same bytes. `tools::recall_prompt` replaces the 1,600 character walk: shared notes (300 characters, each once) plus the hits for the request within 200 tokens. A folder that cannot hold a database falls back to the old walk.

### Safety of the map file

- The prompt block takes notes only. A cluster log entry has an origin level that the taint gate must see; it reaches a model only through `memory_lookup` or the Kerkis `memory_find`, whose result carries the level of the call.
- `memory/index.db`, `-wal` and `-shm` (and the shared `global-memory` one) are protected paths: write, edit and shell tools refuse them.
- A file that is not a database or is corrupt is deleted and built again once, from the notes and logs. `penelope memory reindex` reports a file it cannot remove instead of printing "map rebuilt".
- A forgotten note leaves no text behind: `secure_delete` zeroes freed pages, and after a line left the map the FTS5 segments are merged and the write-ahead log is truncated. A test reads the database files for the forgotten words.
- A log is read again from its start when it is shorter than before or when a hash of its first 64 bytes changed. A same-length edit further in the file is not seen until `reindex`.
- The first opener creates the tables under one write lock; a query is cut to 512 characters and 12 distinct words.

### Sources

Read in the source, as quoted:

- MemGPT, Packer et al. 2023, https://arxiv.org/abs/2310.08560: a small main context and external stores that the model pages through. Retrieval there is model driven; here it is a query.
- A-MEM, Xu et al. 2025, https://arxiv.org/abs/2502.12110: notes with keywords and tags; the paper states about 1,200 tokens per memory operation against 16,900 for the baselines. Its writes need a model call; the map takes the keywords from the words of the line.
- Mem0, Chhikara et al. 2025, https://arxiv.org/abs/2504.19413: 1,764 tokens per query against 26,031 for full context on LOCOMO, at a lower score (66.9 against 72.9). The same trade-off shows here in the budget rows.
- Zep and Graphiti, Rasmussen et al. 2025, https://arxiv.org/abs/2501.13956; HippoRAG, https://arxiv.org/abs/2405.14831, and HippoRAG 2, https://arxiv.org/abs/2502.14802; LightRAG, https://arxiv.org/abs/2410.05779; GraphRAG, https://arxiv.org/abs/2404.16130; RAPTOR, https://arxiv.org/abs/2401.18059: graph and tree indexes that an LLM builds at write time. They are not used, because a write would need a model call and the read path would need an embedding or graph model.
- LLMLingua, https://arxiv.org/abs/2310.05736, and LongLLMLingua, https://arxiv.org/abs/2310.06839 (up to 20 times compression; about 4 times fewer tokens at higher accuracy on NaturalQuestions): need a small language model at read time. Not used. The budget packing takes the idea of one budget over the retrieved parts.
- Progressive disclosure: Anthropic, Agent Skills, https://www.anthropic.com/engineering/equipping-agents-for-the-real-world-with-agent-skills (name and description first, body on demand); Anthropic, advanced tool use, https://www.anthropic.com/engineering/advanced-tool-use (72K tokens of tool definitions down to 8.7K with deferred loading). The hit list with handles and `open` is the same two steps.
- Cache layout: Anthropic prompt caching, https://platform.claude.com/docs/en/build-with-claude/prompt-caching (a hit needs an identical prefix; cache reads cost 0.1 of the input price for most models); Manus, https://manus.im/blog/Context-Engineering-for-AI-Agents-Lessons-from-Building-Manus (stable prefix, deterministic serialization). The memory lines now come first and are byte-stable.
- SQLite FTS5, https://www.sqlite.org/fts5.html: `bm25()` with column weights, prefix queries, `fts5vocab` (used for the document frequency of a word).

### Limits

- The search is lexical. A question with no word in common with the note finds nothing; kind B works only because the topic words match the waypoint path.
- Budget 80 drops kind C from 0.95 to 0.90. The trade is 26 tokens.
- The bench store is synthetic and written in templates; its notes are shorter and more regular than real ones. The token estimate is characters over 4.
- The map is a second copy of every note in a file next to the notes (level 3 text). It lives in the memory folder under the same rights as the notes and no export reads it.
- `graph::tests` count full builds in a shared cache of 8 entries; run in parallel with many other tests they can fail on an unrelated cache clear (they pass alone and with `--test-threads=1`). This was already so before this change.

## What N means

N notes are N lines in waypoint notes (5 per waypoint) and N entries in Kerkis `memory.log` files (100 per cluster). 50 of them are known facts with unique tokens; the rest is noise from 4,000 made-up words. At 50,000 the store has 10,000 waypoints, 500 clusters, 19.4 MB of data and 57.9 MB on disk.

Latencies are milliseconds, p50 / p95 over 14 repeats (CLI, one process per call) or 30 to 50 calls (Kerkis, one server process). "Warm" is a call after the first one in the same server. A CLI call is always a new process, so its first run differs from the rest only by the file cache. The page cache was not dropped (no root), so cold means a new process, not a cold disk.

## Run it

```
python3 cli/tests/data/memory_bench.py --bin target/release/penelope --dir ~/.penelope/tmp/memory-bench/run \
    --notes 100,1000,10000,50000 --sections speed,quality,avail,privacy,warm --json result.json
```

`--dir` must lie under `~/.penelope/tmp/`. The script sets `HOME` to a folder inside `--dir` for every call, so a store without a `config.json` never falls back to the real shared memory. Run it with `systemd-run --user --pipe --wait -p MemoryMax=6G`. A full run takes about 80 seconds; `--sections warm` alone takes 4 seconds at 1,000 to 50,000 notes.

## Speed

| call | N | before | after |
|---|---|---|---|
| `memory find` (CLI) | 100 | 7.6 / 8.3 | 5.2 / 5.7 |
| | 1,000 | 20 / 22 | 15 / 16 |
| | 10,000 | 87 / 102 | 116 / 124 |
| | 50,000 | 294 / 307 | 629 / 657 |
| `memory go`, new walk | 100 | 2.0 / 2.2 | 2.1 / 2.2 |
| | 1,000 | 4.7 / 5.4 | 3.3 / 4.0 |
| | 10,000 | 28 / 33 | 19 / 22 |
| | 50,000 | 123 / 133 | 89 / 104 |
| `memory go`, stored walk | 10,000 | 18 / 21 | 14 / 15 |
| | 50,000 | 76 / 80 | 58 / 63 |
| `memory note` | 100 | 2.1 / 2.7 | 2.6 / 2.7 |
| | 1,000 | 3.4 / 3.9 | 4.1 / 4.7 |
| | 10,000 | 18 / 20 | 19 / 22 |
| | 50,000 | 77 / 87 | 79 / 86 |
| Kerkis `memory_find`, warm | 1,000 | 6.4 / 7.3 | 0.1 / 0.1 |
| | 10,000 | 23 / 27 | 0.5 / 0.6 |
| | 50,000 | 23 / 28 | 2.9 / 4.1 |
| Kerkis `memory_find`, first call | 10,000 | 85 | 105 |
| | 50,000 | 309 | 594 |
| Kerkis `memory_find`, first call after `memory_add` | 1,000 | 11.2 | 0.08 |
| | 10,000 | 100 | 0.4 |
| | 50,000 | 556 | 1.5 |
| Kerkis `memory_search` | 1,000 | 1.2 / 1.8 | 1.1 / 1.6 |
| | 10,000 | 11 / 14 | 13 / 14 |
| | 50,000 | 58 / 68 | 63 / 69 |
| Kerkis `memory_get` | 50,000 | 0.1 / 0.2 | 0.0 / 0.1 |
| Kerkis `memory_add` | 50,000 | 0.1 / 0.2 | 0.1 / 0.3 |
| `memory_get`, one log of 20,000 entries | | 18 | 0.4 |

Peak memory (RSS, MB) of `memory find` and of the Kerkis server after a find, before / after: 100 notes 11 / 11, 1,000 notes 13 / 13, 10,000 notes 21 / 29, 50,000 notes 68 / 101. A `memory note` at 50,000 uses 49 MB.

The "before" `memory find` is faster at 10,000 and above because it was wrong: the graph kept 3,000 nodes, so it searched 3,000 of 60,000 nodes of a 50,000-note store (see Quality). The "after" time is the price of searching all of it.

### Where the time goes

At 50,000 notes one cold `memory find` takes 600 ms. A timing taken before the last two optimizations split 900 ms into 150 ms for reading the 10,000 note files, 75 ms for parsing the 500 logs, 240 ms for linking and 370 ms for the word lists; the changes cut the linking (mention edges are skipped) and the word lists (no regex, fewer copies). A Kerkis server pays this once and then answers in 2 ms. Before 29.11.2026 a write (a note, a log entry) dropped the cache, so the first `memory_find` after it paid the whole cost again: 11 ms at 1,000 notes, 100 ms at 10,000, 556 ms at 50,000 (105 to 389 times a warm find). Now `graph::cached` updates the graph in place (see Cold and warm below). Eight servers that add and find on one store of 10,000 notes finished 1,000 calls in 14.4 s (4.9 s before the fix, when each rebuild searched only 3,000 nodes).

`memory note` and `memory go` read and write `map.json` as a whole: 6.2 MB at 50,000 notes. That is the 80 ms. The cost grows with the number of waypoints, not with the length of a note. `memory_search` reads every log on every call (63 ms at 50,000, no index). Before the fix `memory go` also copied the signpost words of a whole subtree per level and rewrote `map.json` on every stored walk.

Not fixed: an index for `memory_search`, and the 30-second rebuild of the cached graph (a safety net for changes the file stamps do not show).

## Cold and warm

Kerkis `memory_find` in one server process, p50 / p95 in ms, 30 calls per cell (10 for the note row). "First" is the first call of a new server. "After add" is a `memory_add` followed by a `memory_find` for the new entry. "After note" is a `memory note` by another process followed by a `memory_find` for the new note. Before is the binary from 28.11.2026, after is the binary with the in-place update. `--sections warm` measures it.

| N | first | warm | after add, before | after add, after | after note, before | after note, after |
|---|---|---|---|---|---|---|
| 1,000 | 11 | 0.08 / 0.10 before, 0.07 / 0.08 after | 11.2 / 12.8 | 0.08 / 0.09 | 11.4 / 12.5 | 1.4 / 1.7 |
| 10,000 | 98 before, 129 after | 0.46 / 0.51 before, 0.46 / 0.60 after | 100 / 120 | 0.37 / 0.64 | 102 / 120 | 13 / 15 |
| 50,000 | 579 before, 511 after | 2.3 / 2.9 before, 2.0 / 2.4 after | 556 / 586 | 1.5 / 2.1 | 566 / 606 | 67 / 73 |

After an add the find costs the same as a warm find within noise (0.08 against 0.07, 0.37 against 0.46, 1.5 against 2.0 ms). After a note it costs 1.4 / 13 / 67 ms; the rest is parsing `map.json` (6 MB at 50,000 notes) and one `stat` per waypoint. The new entry was found in every call (0 misses in 90 adds and 30 notes).

How it works. `graph::cached` keeps the graph of a store with the stamps (time, size) of the files it watched. When a stamp changed it calls `Graph::update` instead of building again:

- A cluster log that grew: only the bytes after the old size are read, the new lines become nodes, and the word lists, the path list and the file and link nodes of those lines are extended. The old part must end at a line end, and the log must not have shrunk.
- A `memory note`: every waypoint whose notes file has another stamp is read again; its old words leave the word lists and its new words enter. A new waypoint becomes a node with the child edge from its parent.
- Anything else builds the graph again: a changed `uses.json`, a vanished waypoint or log, a note that names a file or link it did not name before (a derived node would gain or lose an edge), or a graph that another caller still holds (it is never changed under them).

A test compares the updated graph with one built from scratch (nodes, edges, answers for nine queries, with and without the person flag). The graph is still built again after 30 seconds, so a change the stamps miss (a note file edited by hand) shows up within that time.

## Quality

50 questions about 50 known facts, three kinds. A: the words of the stored sentence ("what is the owner of X"). B: the attribute as a synonym ("tell me the responsible for X"). C: the question from the value ("which one has V as its snapshot"). Recall is the share of questions whose fact is among the top 1 or top 5 pointers. `memory_search` is shown with the raw question and with the question words removed.

| N | tool | before @1 / @5 | after @1 / @5 |
|---|---|---|---|
| 100 | `memory_find` | 0.68 / 0.68 | 1.00 / 1.00 |
| 1,000 | `memory_find` | 0.68 / 0.68 | 1.00 / 1.00 |
| 10,000 | `memory_find` | 0.36 / 0.36 | 1.00 / 1.00 |
| 50,000 | `memory_find` | 0.08 / 0.08 | 1.00 / 1.00 |
| any | `memory_search`, raw question | 0.00 / 0.00 | 1.00 / 1.00 |
| any | `memory_search`, keywords only | 0.34 / 0.34 | 1.00 / 1.00 |

What was wrong: (1) the graph kept 3,000 nodes, so at 10,000 notes 64 percent of the facts were missing and at 50,000 92 percent. (2) A question word such as "which" or "has" counted in the denominator of the score, so a question with one matching word fell under the threshold of 0.2 (kind C failed at every N). (3) `memory_search` needs every word, so no paraphrase matched.

The 1.00 is an upper bound. The facts carry unique tokens, so every paraphrase still shares one rare token with its fact. The search is lexical: a question that shares no word with the note finds nothing at any N.

## Availability

| case | before | after |
|---|---|---|
| 1,000 sequential calls, 10,000 notes | 1000 answered, p50 11.4 then 11.7 ms, exit 0 | 1000 answered, p50 11.9 then 12.0 ms, exit 0 |
| 8 parallel servers, 1,000 calls, 400 adds | all answered, 400 unique ids, 400 in the log | same |
| 2 and 8 writers of `memory note` to one waypoint (50 and 200 notes) | 1 and 7 to 10 notes lost | 0 lost |
| `map.json` cut in half, then `memory note` | 112 waypoints, 3 left; the note files stay as orphans | 114 waypoints; old file kept as `map.json.corrupt-TIME`, map rebuilt from the notes |
| note file with non-UTF-8 bytes or garbage, then `memory note` into it | the file is replaced by 1 header and 1 line | readable lines kept, original bytes kept as `NAME.md.bad-TIME` |
| note file with a half-written last line | the half line stays | the half line stays a line of its own |
| read-only folder, `memory note` | prints "noted at", exit 0, nothing written | "NOT noted. cannot lock ...: Permission denied", exit 1 |
| read-only cluster folder, `memory_add` | waits 10 s, then "stayed locked" | "NOT added. cannot lock ...: Permission denied" at once |
| missing folder | creates it, answers "unknown" | same (an empty memory is no error) |
| 126 KB note by CLI, 10 MB line in a note file, 1 MB value by MCP | all work: 8 ms, `find` 48 ms, value cut to 1,000 characters | same |
| log line with bad bytes, bad bytes on stdin | the line is read, the server answers a parse error and goes on | same |
| `memory_add` into a log with 20,000 entries | 1.2 ms | 1.0 ms |

The loss from concurrent writers varies by run: with 8 writers 9, 7 and 10 of 200 notes in three runs. The race window is short, so a slower disk or more writers lose more. The two cases that destroyed data in every run were the cut `map.json` and the note file with bad bytes. Both are fixed.

## Privacy

Level 3 (person) nodes appear only with `--allow-person` (Kerkis) or `--include-person` (export). The bench checks this at every N:

| N | `memory_find` without the flag, level 3 pointers in 20 queries | export without the flag, level 3 nodes | `memory_add` with level 3 and no flag |
|---|---|---|---|
| 100 to 50,000 | 0 | 0 | refused |

With the flag the same queries return level 3 pointers (20 of 20) and the export holds them (25 at 100 notes, 3,000 at 50,000). `memory find` on the command line is the person's own tool and shows level 3 notes without a flag; that did not change.

Kerkis `memory_search` and `memory_get` also keep level 3 log entries in without `--allow-person`: search caps `l_max` at 2, and get answers "NOT shown". Before 28.11.2026 both returned them.

One change in the export: without `--include-person` the notes are no longer read at all. Before, the 3,000-node cap was filled with notes that the export then dropped, so a default export of a 50,000-entry memory held 0 nodes. It now holds the newest 3,000 entries.

## What was fixed

1. Writes in `memory.rs` take the lock `memory.lock`, read `map.json` and `paths.json` again if another process changed them, and write through a temporary file and a rename (`fslock.rs`). Eight writers lose no note.
2. A damaged or missing `map.json` is kept as `map.json.corrupt-TIME` and rebuilt from the note files. A map that cannot be read (permission) refuses the write instead of starting an empty map.
3. A note file is read with replacement characters for bad bytes. Before a rewrite the original bytes are copied to `NAME.md.bad-TIME`.
4. `Memory::try_note` returns the error; `memory note` prints `NOT noted. REASON` and exits 1. `Memory::note` prints the error on stderr.
5. The lock fails in about 10 ms in a read-only folder (5 refused tries) instead of waiting 10 seconds. `memory_add` uses the same lock.
6. `memory_get` reads up to its line instead of parsing the log; `memory_add` counts lines in 64 KB blocks.
7. `memory_find` searches all waypoints and all log lines through word lists, ignores question words and unknown words in the score, and skips mention edges.
8. `memory_search` falls back to the entries with the rarest query words when no entry holds every word. The answer says `mode: ranked`.
9. `memory go` scores a subtree in one walk without copies, and a stored walk writes `paths.json` only. `paths.json` keeps at most 800 walks.
10. A default export does not read level 3 notes.
11. `memory_find` after a write updates the cached graph in place instead of building it again: 556 ms became 1.5 ms after a `memory_add` and 566 ms became 67 ms after a `memory note` at 50,000 notes.

## Assumptions

- Timings come from one machine (16 threads, warm file cache) with the release profile. Compare before and after, not the absolute numbers.
- No fsync before the rename. A killed process cannot leave half a file; a power cut can still lose the last write.
- The lock is a file. A process killed while it holds the lock leaves it for 30 seconds.
