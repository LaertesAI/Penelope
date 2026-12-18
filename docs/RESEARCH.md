# Research results

What the lab measured with Penelope, with the date, the numbers, the paper or log it comes from, and the runs that failed. The data date is 2026-11-30.

## How to read the numbers

- Main model Claude Sonnet, weaker model Claude Haiku, both through the `claude` command, unless a row says otherwise.
- EUR are computed list prices of the Claude subscription called through the `claude` command. No money was spent. The one exception in kind is the tool index run, which used OpenCode Go and is also a computed list price.
- Every arm ran once. No row is a proven difference unless it says so.
- The table of the first test with 50 tasks uses an old price table (Sonnet 3/15, Haiku 0.8/4.0 USD per million tokens). The corrected table is Sonnet 2/10 and Haiku 0.1/0.5. Every number says which one it uses.
- "Paper" names a paper of the lab's research repository. That repository is private, so the papers are cited by name only.

## Summary

| Date | What | Result | Source |
|---|---|---|---|
| 2026-11-26 | First test with 50 tasks: Haiku cluster against Sonnet alone | cluster 39 of 50, large 35 of 50, p = 0.125 | Paper 64, The cluster loop; Paper 68, How many tasks does a comparison need |
| 2026-11-26 | Cluster loop, two rounds and a hold-out | all arms 50 of 50, saturated | Paper 64, The cluster loop |
| 2026-11-30 | SWE-bench 50: Sonnet alone, Haiku cluster, cascade | 21, 17 and 19 of 50. The cascade loses | lab log of 2026-11-30 |
| 2026-11-30 | Measurement 4: orchestrator, subagents, large | 40, 38, 39 of 40, saturated, no delegation | lab log of 2026-11-30 |
| 2026-11-29 | Handover test: whiteboard against neighbour notes | the rule missed, board off by default | lab log of 2026-11-29 |
| 2026-11-30 | Tool index (Mitos) on 50 tasks | -51.9 % input tokens, 47 solved against 50, p = 0.25 | lab log of 2026-11-30 |
| 2026-11-30 | Desktop answer time | 89.2 s down to 5.4 s | lab log of 2026-11-30 |

## First test with 50 tasks (2026-11-26)

Own task set, run with `penelope eval`. Source: Paper 64, section 2, and Paper 68.

| Setup | Solved of 50 | Computed EUR (old price table) | Seconds |
|---|---|---|---|
| large (Sonnet alone) | 35 | 1.22 | 447 |
| large with subagents | 39 | 6.22 | 1,638 |
| cluster (Haiku workers, profile `eval-small`) | 39 | 1.03 | 905 |

- Paired, the cluster solved 4 tasks that large missed. Large solved none that the cluster missed. Exact McNemar p = 0.125.
- This is a first test with 50 tasks and no proven lead. At 50 tasks the smallest difference the test can see is about 11 points at 80 % power.
- At the corrected prices the same tokens give 0.81 EUR for large and 0.13 EUR for the cluster. That is a cost ratio of 0.16. Both figures are derived from the stored token counts.
- 10 of the 11 cluster failures were a sandbox that refused `mv` or `rm`. The cluster did not fail on the code.
- The cluster took 2.0 times the time of large.

## Cluster loop and hold-out (2026-11-26)

Source: Paper 64, sections 4 and 5.

| Round | Large | Cluster |
|---|---|---|
| Round 1 | 50 of 50, 307.8 s | 50 of 50, 818.9 s |
| Round 2 (validator off) | not run | 50 of 50, 372.4 s |
| Hold-out, 50 new tasks | 50 of 50, 345.0 s | 50 of 50, 548.9 s |

On the hold-out the two arms are equal on hits (p = 1.0). The set is saturated and cannot separate them. The EUR of these rounds have no stated price basis and are left out.

## SWE-bench, 28 tasks (tuning set, before 2026-11-27)

Cost mode (`route: "auto"`), tuned variant K9, see [`ROUTING.md`](ROUTING.md).

| Setup | Solved of 28 | Computed EUR (corrected prices) |
|---|---|---|
| large (Sonnet alone) | 8 | 1.51 |
| cluster, base | 8 | 0.31 |
| cluster with K9 | 8 | 0.14 |
| Claude Code alone (Haiku, effort low) | 9 | 0.16 |

- K9 cost 9.6 % of large, the base cluster 20.8 %. Solved counts are equal (b = 0, c = 0, p = 1.0).
- Claude Code alone solved 1 task more than K9 (b = 1, c = 0, p = 1.0). The K9 saving is therefore not a Penelope lead over a plain Haiku run.
- Large on a separate 20-task hold-out solved 11 of 19 scored tasks. K9 on the same hold-out is not measured.

## SWE-bench, 50 tasks (2026-11-30)

One run per arm, same repositories in the same order.

<p align="center"><img src="charts/swebench50-arms.png" alt="SWE-bench 50: Sonnet alone 21 of 50 for 2.16 EUR, Haiku cluster 17 of 50 for 2.63 EUR, cascade 19 of 50 for 4.82 EUR" width="80%"></p>

| Setup | Solved of 50 | Computed EUR | Seconds |
|---|---|---|---|
| large (Sonnet alone) | 21 | 2.16 | 5,385 |
| cluster (Haiku, no validator) | 17 | 2.63 | 8,194 |
| cluster-cascade (Haiku worker and validator, Sonnet once after a FAIL; 16 of 50 escalated) | 19 | 4.82 | 10,931 |

- **The cascade loses.** It solved 2 tasks fewer than Sonnet alone, at 2.2 times the cost and 2.0 times the time.
- Against Haiku alone the cascade gained 2 tasks for 2.18 EUR more.
- Haiku cost more than Sonnet here although its list price per token is lower (Haiku 0.1/0.5, Sonnet 2/10 USD per million tokens). The token counts that would explain it are not recorded. The cause is unverified.
- Consequence: the cluster and the cascade are not a cost saving on SWE-bench. The cost mode saving above holds on the 28 tuning tasks only.

## Measurement 4 (2026-11-30)

40 tasks, check command hidden, Claude command.

| Arm | Solved of 40 | Computed EUR | Seconds | Started |
|---|---|---|---|---|
| orchestrator (Haiku, may start clusters) | 40 | 1.48 | 1,858 | 0 clusters |
| agent with subagents (Sonnet) | 38 | 1.16 | 1,071 | 0 subagents |
| large (Sonnet alone) | 39 | 1.17 | 1,044 | none |

- **The measurement is saturated.** Neither arm delegated, so it says nothing about clusters.
- The Haiku orchestrator cost 27 % more and took 78 % longer. It wrote 298,519 output tokens against 75,926 for Sonnet.

## Handover test: whiteboard (2026-11-29)

10 tasks, 2 repeats, 40 runs, Haiku, a chain of three parts (A, B, C). Compares the whiteboard with the plain notes of the neighbour part. See [`WHITEBOARD.md`](WHITEBOARD.md).

| | Neighbour notes | Whiteboard |
|---|---|---|
| Facts lost, of 140 | 0 | 1 (regex count; 0 by a semantic count in both arms) |
| Input tokens per part | 7,923 | 9,559 (+1,636) |
| Rounds in part A | 9.2 | 16.9 |
| Seconds per run | 42.4 | 52.2 |

- **The rule was missed.** The rule was at least 30 % fewer lost facts. The notes lost none, so the board could not improve on them. The board stays off by default.
- 23 of 40 runs wrote the file of part C to the wrong folder. The cause was fixed afterwards.

## Tool index: Mitos (2026-11-30)

DeepSeek V4.1 Flash through OpenCode Go, 50 tasks (20 calibration, 30 hold-out). The Mitos tool index against the full tool list, one run per arm. See [`MITOS.md`](MITOS.md).

<p align="center"><img src="charts/schema-index-tokens.png" alt="Schema index: input tokens 5.68 million without, 2.73 million with the index; solved 50 and 47 of 50" width="80%"></p>

| | Full tool list | Tool index |
|---|---|---|
| Input tokens | 5.68 M | 2.73 M (-51.9 %) |
| Computed EUR | 0.869 | 0.440 (-49.4 %) |
| Seconds | 1,683 | 1,369 (-18.7 %) |
| Solved of 50 | 50 | 47 |

- The saving is measured and larger than the predicted -35 to -48 %. It holds on both parts: -49.7 % on calibration, -53.4 % on hold-out.
- The index arm lost 3 tasks and won none (p = 0.25). A loss of 3 tasks is not ruled out as noise, and which 3 tasks it lost is not yet looked at.

## Desktop answer time (2026-11-30)

| | Seconds |
|---|---|
| One answer before the fix | 89.2 (81 s inside the tool `tree`) |
| After the fix, effort high | 5.4 |
| After the fix, effort medium | 3.3 |

- Cause: the process kept the home folder as its working folder, so `tree` listed all of it. The fix sets the working folder at start.
- One question per setting, Sonnet through the `claude` command. No repeat series.
- AI reviewers rated the desktop design 6.0 to 7.9 (Sonnet) and 6.5 to 8.1 (Opus) over several rounds. That is a review by models, not a user study.

## Single requests (2026-11-23 to 2026-11-24)

| What | Number | Runs |
|---|---|---|
| Output of `cargo tree` that reached the main model | 168 of 6,947 characters | 1 |
| Tokens of searching that stayed on Haiku in one request | 12,218 on Haiku, 8,669 on Sonnet | 1 |
| Tool calls with 2 lessons in the prompt | 1, down from 2 | 1 pair |
| Output tokens with 2 lessons in the prompt | 401, down from 656 | 1 pair |
| Made-up token that stayed hidden from the model | 5 of 5 turns | 5 |

No comparison run without condensing exists. No run of the lesson pair returned the right count. Every real run is in [`RUNS.md`](RUNS.md).

## Checker and gates

- Eurykleia, the shape check of tool calls, reported 0 problems in 309 calls of one SWE-bench run while 20 of 28 tasks failed. A shape check does not see a wrong patch. The executable checker came from that result, see [`CHECKER.md`](CHECKER.md).
- Gates for outside text: on 65 written injection scenarios a scripted model that always obeys the injection reached its target in 65 of 65 scenarios without gates and in 0 of 65 with gates. 7 of 30 benign tasks needed an extra question in auto mode. See [`KERKIS-GATES.md`](KERKIS-GATES.md).
- Privacy filter on synthetic documents: [`PRIVACY-FACTORY.md`](PRIVACY-FACTORY.md).
- Memory speed and quality on synthetic stores: [`MEMORY.md`](MEMORY.md).

## The Laertes tool-calling model

The tool-calling model Nostos is in training. Its first rounds stay below the untrained base on the official BFCL benchmark. No Laertes model is released.

## What is not measured

- No arm of any table has a repeat run. Day-to-day spread is unknown.
- The first test with 50 tasks and the tool index do not separate their arms statistically (p = 0.125 and p = 0.25).
- No run compares the cost mode on the 20-task hold-out.
- A task set with tasks that one model cannot do in one context, the case clusters are built for, has not been run.
- Windows and macOS were compiled and tested in CI only, never run by hand.

---

## Updates 2026-12-11 bis 2026-12-17 (LTP v2 Triangle, Project-Graph & Claude-CLI-Vergleich)

### 1. Monolith vs. Triangle-Cluster mit lokalen 1.5B / 0.6B Modellen (2026-12-11)
Quelle: [`BENCHMARK-2026-12-11.md`](BENCHMARK-2026-12-11.md). Cloud-Provider in beiden Armen identisch (`opencode` / `deepseek-v4.1-flash`), lokale Modelle: `Telemach 1.5B` (CUDA, 4-bit) und `Nostos 0.6B` (CPU, 4-bit).

| Aufgabe / Aufbau | Bestanden | Cloud-Tokens | Lokal-Tokens | Wandzeit | Cloud-Ersparnis vs. Monolith |
|---|---:|---:|---:|---:|---:|
| `ledger.py` — Monolith (`penelope ask`, Solo-Cloud) | **8 / 8** | 261.529 | 0 | 71,88 s | Baseline |
| `ledger.py` — Triangle Cloud (`var1_all_cloud`, gleiches Modell) | **8 / 8** | **6.047** | 180 | **23,52 s** | **−97,7 %** |
| 3-Modul-DAG (`models -> storage -> service`) — Monolith-Baseline | 3 / 3 | 56.977 | 0 | — | Baseline |
| 3-Modul-DAG — LTP v2 Hybrid (**8/8 Slots lokal durch Telemach 1.5B**) | **3 / 3** | **4.890** | 2.544 | 50,15 s | **−91,4 %** |
| `ledger.py` — `triangle build --overwrite --check` (Cloud-Fallback) | **8 / 8** | **9.322** | 0 | — | **−83,6 %** |

*(Hinweis: Im ersten v1-Lauf ohne deterministisches `--check`-Gate blieben die rein lokalen Hybrid-Arme bei 2/8 stehen; erst nach den AST-Patcher-/Gate-Fixes bestanden `live_multifile_ltp_v2_integration` 3/3 und `triangle build --check` 8/8.)*

### 2. Reines Claude-Ökosystem vs. Penelope-Ökosystem — gleiches Modell `Sonnet` (2026-12-17)
5 vage Multi-File-Refactor-Aufgaben auf dem 81-Dateien-`hard_repo` (Dateinamen aus allen Prompts entfernt, `--hide-check`, beide Arme müssen suchen).

| Aufbau (exakt dasselbe Modell `Sonnet`) | Gelöst | `in + cache_write` | `cache_read` | `out` | EUR (`2/10` Listenpreis) | EUR (Claude `total_cost_usd`) | Zeit |
|---|---:|---:|---:|---:|---:|---:|---:|
| **Reines Claude CLI** (`claude -p --model sonnet`, kein Penelope) | 5 / 5 | 200.054 | 572.123 | 2.571 | 0,5062 € | 0,8124 € | 59,9 s |
| **Penelope-Ökosystem** (`large-1797501743959`, Prefix-Cache + Graph + Harness) | 5 / 5 | **54.646 (−72,7 %)** | 872.160 | 4.380 | **0,3013 € (−40,5 %)** | — *(−62,9 % vs. Claude-Bill)* | 65,4 s |

### 3. Project-Graph-Ablation & 3×-ABBA-Benchmark (2026-12-17)
- **Same-Model Graph-Ablation (`Haiku` vs. `Haiku`, `hard_calib` Tasks 2–10, 100 % warmer Cache, `cluster-1797498572242` vs. `cluster-1797498697876`):**
  - Gelöst: `10/10` vs. `10/10` | Gesamt-Input: `−17,7 %` | Output: `−23,9 %` | Kosten: **`−13,9 %`** | Zeit: `−13,8 %`.
  - Auf `hard-rename-load-rows` (Multi-File-Suche): **`−63,6 %`** Gesamt-Input, **`−48,2 %`** Kosten, **2,21× schneller**.
- **3× ABBA (`A1→B1→B2→A2→A3→B3`, 5 vage Multi-File-Aufgaben, 30/30 bestanden):**
  - Monolith `Sonnet` (ohne Graph): `964.628 ± 25.780` Gesamt-Input, `0,3262 ± 0,0366 €`, `63,7 ± 2,4 s`.
  - Graph-Cluster `Haiku` (PPR + Call-Sites): `838.060 ± 25.545` Gesamt-Input (`−13,1 %`), **`0,0208 ± 0,0005 €` (−93,6 % real)**, `113,9 ± 8,0 s`. *(Auf Sonnet-Preis normiert wäre Haiku wegen 3,18× mehr Output +27,4 % teurer — die −93,6 % stammen aus der Kombination günstiges Modell + Graph.)*

### 4. Claude Code gegen Penelope `main` gegen Penelope mit Token-Fixes, gleiches Modell `Sonnet` (2026-12-17)
10 Aufgaben aus `hard_holdout.jsonl` (eine je Familie, Liste in `cli/tests/data/eval/ab10.jsonl`), Prüfbefehl verborgen, 3 Runden. Die Reihenfolge der Arme wechselt je Runde (C M N, N M C, M C N). Skript: `cli/tests/data/eval/ab_claude_vs_penelope.py`. Rohdaten, 90 Zeilen: `docs/bench/2026-12-17-claude-vs-penelope.jsonl`.

- Claude Code: `claude -p --model sonnet --effort high --strict-mcp-config` ohne MCP-Server, derselbe Aufgabentext wie `penelope eval --hide-check`.
- Penelope: `penelope eval --setup large --hide-check`, `main` = a381860, neu = Branch `core/token-sparen` (vor den Review-Fixes gebaut; die Fixes betreffen den API-Pfad, gemessen wurde der claude-cli-Pfad).
- Kosten: eine Formel für alle Arme, Eingabe und Cache-Schreiben 2 €, Cache-Lesen 0,2 €, Ausgabe 10 € je Million Tokens.

| Mittel ± Abweichung über 3 Runden | Claude Code | Penelope `main` | Penelope neu |
|---|---:|---:|---:|
| gelöst | 28 / 30 | 29 / 30 | **30 / 30** |
| Eingabe + Cache-Schreiben | 240.516 ± 592 | 37.480 ± 2.496 | 37.853 ± 1.912 |
| Cache-Lesen | 999.985 ± 89.317 | 1.146.279 ± 56.425 | **527.601 ± 19.627** |
| Ausgabe | 8.940 ± 651 | 11.613 ± 709 | 11.665 ± 510 |
| Kosten | 0,770 € ± 0,026 | 0,420 € ± 0,014 | **0,298 € ± 0,009** |
| Zeit | 105,1 s ± 1,9 | 122,1 s ± 6,4 | 124,3 s ± 17,7 |

- Penelope neu kostet 61,3 % weniger als Claude Code, `main` 45,4 % weniger. Der neue Stand ist in allen 3 Runden und bei allen 10 Aufgaben günstiger.
- Gegen `main` spart der neue Stand 29,1 %. Die Werkzeugliste geht als Index mit `tool_describe` an Claude Code (64.187 auf 17.743 Bytes), das halbiert das Cache-Lesen.
- Penelope braucht 18 % länger und schreibt 30 % mehr Ausgabe als Claude Code.
- Claude Code hat kein Rundenlimit (die Version 2.1.323 kennt `--max-turns` nicht), Penelope stoppt nach 12 Runden.
- Claude Codes eigene Rechnung (`total_cost_usd`) ergab 1,151 USD ± 0,018 je Runde. Sie nutzt andere Preise und ist hier nicht verglichen.

### 5. SWE-bench Lite: Claude Code gegen Penelope Monolith gegen Penelope Triangle-Modus, gleiches Modell `Sonnet` (2026-12-17)
15 Aufgaben aus SWE-bench Lite (Liste: `cli/tests/data/eval/swebench_lite15_ids.txt`), 3 Runden, Prüfung mit `swebench_check.py` nach Penelope#181. Jede Aufgabe ist mit der Referenzlösung aus `princeton-nlp/SWE-bench_Lite` geprüft: an der Basis fällt sie durch, mit der Referenzlösung besteht sie (15 von 15). Skript: `cli/tests/data/eval/swebench_claude_vs_penelope.py`. Rohdaten, 135 Zeilen: `docs/bench/2026-12-17-swebench-lite-claude-vs-penelope.jsonl`.

- Claude Code: `claude -p --model sonnet --effort high --strict-mcp-config` ohne MCP-Server, in einem git worktree am `base_commit`, derselbe Aufgabentext wie `penelope eval`.
- Penelope Monolith: `penelope eval --setup large`, Stand 20c0822 (#179 und #180). Reihenfolge der Arme wechselt je Runde (C P, P C, C P).
- Penelope Triangle-Modus: `penelope eval --setup triangle`, Stand #182 vor den Review-Fixes zur Buchung (die Fixes betreffen den Chat-Pfad und HTTP-Slots, gemessen wurde nur claude-cli). Sonnet orchestriert, Haiku steht für `telemach_code` bereit. Eigener Lauf nach den beiden anderen Armen.
- Kosten: eine Formel für alle Arme, Eingabe und Cache-Schreiben 2 €, Cache-Lesen 0,2 €, Ausgabe 10 € je Million Tokens.

| Mittel ± Abweichung über 3 Runden | Claude Code | Penelope Monolith | Penelope Triangle-Modus |
|---|---:|---:|---:|
| gelöst | 41 / 45 | 41 / 45 | **42 / 45** |
| Eingabe + Cache-Schreiben | 406.502 ± 8.308 | 153.408 ± 7.392 | **144.817 ± 6.010** |
| Cache-Lesen | 3.614.218 ± 225.305 | 2.179.480 ± 164.934 | **2.010.879 ± 306.986** |
| Ausgabe | **34.217 ± 1.154** | 52.751 ± 4.144 | 47.151 ± 1.567 |
| Kosten | 1,878 € ± 0,067 | 1,270 € ± 0,089 | **1,163 € ± 0,085** |
| Zeit | 513 s ± 184 (Modell) | 803 s ± 102 (mit Prüfung) | 520 s ± 21 (Modell) |

- Der Triangle-Modus kostet 38,1 % weniger als Claude Code, der Monolith 32,4 % weniger. Beide lösen mindestens so viele Aufgaben.
- Haiku lief im Triangle-Modus kein einziges Mal: Der Router ordnet SWE-Aufgaben als Änderung an bestehendem Code ein, und Sonnet schrieb jeden Fix selbst. Der Abstand zum Monolithen kommt aus weniger Lesen und weniger Ausgabe in diesem Modus, nicht aus Delegation.
- Die Zeit des Monolithen enthält Worktree und verborgene Prüfung (etwa 157 s je Runde); seit #182 speichert `penelope eval` die Modellzeit getrennt (`model_ms`). Mit Modellzeit liegt der Triangle-Modus gleichauf mit Claude Code.
- Penelope schreibt 38 bis 54 % mehr Ausgabe als Claude Code, am meisten beim Monolithen bei `django__django-15738` (27.001 gegen 12.249 Tokens je Lauf).
- `django__django-16229`: Monolith 0 von 3, Triangle-Modus 2 von 3, Claude Code 2 von 3. Der Monolith schrieb dort keinen Reproduktionstest.

### 6. Neubau-Aufgaben: Haiku arbeitet, Sonnet prüft (2026-12-18)
8 Neubau-Aufgaben (`nb-calc` bis `nb-ttlcache`), 3 Runden, verborgene Prüfung je Aufgabe. Rohdaten, 96 Zeilen plus Verbrauch: `docs/bench/2026-12-18-newbuild-twp-haiku-sonnet.jsonl`.

- Claude Code und Penelope Monolith: `Sonnet` allein, Lauf vom 17.12.
- twp4: Sonnet plant, Haiku baut die Module und schließt mit Werkzeugen ab, Sonnet prüft ohne Werkzeuge.
- twp5: Haiku plant und baut, Sonnet prüft nur. Nach zwei abgelehnten Prüfungen übernimmt Sonnet.
- Kosten: dieselbe Formel wie oben. Haiku 5.5 kostet laut Preisliste ein Zwanzigstel von Sonnet (0,10/0,50 $ gegen 2/10 $ je Million Tokens bei Prompts bis 100.000 Tokens).

| je Runde | Claude Code | Monolith | twp4 | twp5 |
|---|---:|---:|---:|---:|
| gelöst (3 Runden) | **23 / 24** | 21 / 24 | 21 / 24 | 22 / 24 |
| Kosten | 1,631 € | 0,936 € | 1,013 € | **0,546 €** |
| Zeit | 1050 s (Wand) | 370 s (Modell) | 1910 s (Modell) | 2075 s (Modell) |

- twp5 kostet 41,7 % weniger als der Monolith und 66,5 % weniger als Claude Code.
- Kosten twp5 je Runde: Sonnet-Prüfung 0,219 €, Haiku-Abschluss 0,140 €, Haiku-Pipeline 0,139 €, Sonnet als Ersatz 0,048 €.
- Sonnet übernahm einmal in 24 Läufen (`nb-inventory`, Runde 1): Haikus Plan war ungültig. Seit 046abda geht ein ungültiger Plan an den Haiku-Abschluss.
- `nb-router` und `nb-ttlcache` fielen je einmal durch, obwohl Sonnets Prüfung bestanden war.
- twp5 braucht 5,6-mal so viel Modellzeit wie der Monolith. Haiku läuft lange Werkzeugschleifen mit 25 Abschlüssen und 524.823 Ausgabe-Tokens.

### 7. Neubau-Aufgaben: Tests und Mutanten vor der Prüfung (2026-12-18)
Gleiche 8 Aufgaben, 3 Runden, gleiche Formel wie in Abschnitt 6. Stand 0323034 (Penelope#187). Rohdaten mit Verbrauch: `docs/bench/2026-12-18-newbuild-twp6.jsonl`.

- twp6: wie twp5, dazu ein Beweis vor der Prüfung. Die Tests des Workers laufen, dann 4 bis 8 Mutanten (Operator-Tausch) in frischen Kopien.
- Fallen die Tests durch, geht der Fehler ohne Prüfung zurück an Haiku. Fangen die Tests jeden Mutanten, endet der Schritt ohne Prüfung.
- Sonst liest Sonnet die Tests, eine Gliederung des Codes und die überlebenden Mutanten.

| je Runde | Monolith | twp5 | twp6 |
|---|---:|---:|---:|
| gelöst (3 Runden) | 21 / 24 | 22 / 24 | 22 / 24 |
| Kosten | 0,936 € | **0,546 €** | 0,585 € |
| Sonnet-Prüfung | | 0,219 € (25 Aufrufe) | 0,159 € (18 Aufrufe) |
| Haiku-Abschluss | | 0,140 € (25 Aufrufe) | 0,184 € (36 Aufrufe) |
| Haiku-Pipeline | | 0,139 € | 0,134 € |
| Sonnet als Ersatz | | 0,048 € (1 Lauf) | 0,107 € (4 Läufe) |
| Modellzeit | 370 s | 2075 s | 2582 s |

- 18 von 24 Läufen endeten ohne Prüfung, weil die Tests jeden Mutanten fingen. 16 dieser 18 bestanden die verborgene Prüfung.
- Beide Fehlschläge sind `nb-router` in Runde 1 und 3: Haikus Tests fingen jeden Mutanten, deckten aber eine Regel der Aufgabe nicht ab.
- Die Prüfung kostet 27 % weniger. Dafür laufen 11 Haiku-Abschlüsse mehr, weil fehlgeschlagene Tests zurück an Haiku gehen, und Sonnet übernimmt 4-mal statt 1-mal.
- Ergebnis: twp6 kostet 7 % mehr als twp5 bei gleicher Trefferzahl. Mit n = 24 je Arm ist der Unterschied nicht von Streuung zu trennen. twp5 bleibt der günstigste gemessene Stand.
- Der Beweis ist trotzdem nützlich: Er ersetzt 75 % der Prüfungen ohne Modellaufruf und funktioniert auch mit lokalem `main`.

### 8. Neubau-Aufgaben: weniger Denken, Regel-Abgleich, kein Sonnet nach grünen Tests (2026-12-18)
Gleiche 8 Aufgaben, 3 Runden, gleiche Formel wie in Abschnitt 6. Rohdaten: `docs/bench/2026-12-18-newbuild-twp7.jsonl`, `-twp8.jsonl`, `-twp9.jsonl`.

- twp7: Stand 05a17ad (mit Penelope#188). Haiku läuft in Pipeline und Abschluss mit `effort: medium` statt `high`. Sonst wie twp6.
- twp8: twp7 plus Regel-Abgleich (Penelope#190). Fangen die Tests jeden Mutanten, vergleicht ein kurzer Sonnet-Aufruf die Regeln der Aufgabe mit einem Testindex.
- twp9: twp8 plus Penelope#191. Grüne Tests im zweiten Durchgang beenden den Schritt ohne zweite Prüfung und ohne Sonnet.
- Grund für #191: In twp6 und twp7 übernahm Sonnet 8-mal. In allen 8 Läufen ergänzte Sonnet nur Tests und änderte keinen Code, je etwa 0,12 €.

| je Runde | Claude Code | twp6 | twp7 | twp8 | twp9 |
|---|---:|---:|---:|---:|---:|
| gelöst (3 Runden) | 23 / 24 | 22 / 24 | 22 / 24 | **24 / 24** | 23 / 24 |
| Kosten | 1,631 € | 0,585 € | 0,514 € | 0,571 € | **0,425 €** |
| je gelöste Aufgabe | 0,213 € | 0,080 € | 0,070 € | 0,071 € | **0,055 €** |
| Sonnet-Prüfung | | 0,159 € (18) | 0,142 € (16) | 0,186 € (27) | 0,147 € (24) |
| Haiku-Abschluss | | 0,184 € (36) | 0,143 € (36) | 0,166 € (47) | 0,153 € (44) |
| Haiku-Pipeline | | 0,134 € | 0,120 € | 0,133 € | 0,125 € |
| Sonnet als Ersatz | | 0,107 € (4) | 0,109 € (4) | 0,085 € (3) | 0 € (0) |
| Modellzeit | | 2582 s | 2123 s | 2529 s | 2302 s |

- `effort: medium` senkt die Haiku-Ausgabe im Abschluss von 681.294 auf 515.332 Tokens. twp7 kostet 12 % weniger als twp6.
- Der Regel-Abgleich beseitigt die Fehlschläge, bei denen die Tests jeden Mutanten fingen und trotzdem eine Regel fehlte. twp8 löst als erster Arm alle 24 Aufgaben.
- twp9 kostet 26 % weniger als twp8 und 74 % weniger als Claude Code, bei gleicher Trefferzahl wie Claude Code. Sonnet übernahm kein einziges Mal.
- Der Fehlschlag in twp9 (`nb-ttlcache`, Runde 1) endete über den Regel-Abgleich, nicht über den neuen Weg aus #191.
- Nach dem Review wurden #190 und #191 vor dem Merge noch angepasst. Der Testindex zeigt jetzt die erste `assert`-Zeile. `TestsPass` greift nur, wenn schon der erste Durchgang grüne Tests hatte. Diese Fassung ist nicht neu gemessen.
- Ein lokales `weak` erreicht keinen dieser Wege und schließt wie bisher auf dem Hauptmodell ab.
- Mit n = 24 je Arm sind 1 bis 2 Treffer Unterschied nicht von Streuung zu trennen.
