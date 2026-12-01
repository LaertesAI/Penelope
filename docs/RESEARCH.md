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
