# Flight recorder

Penelope can write every tool call of a model loop to a local file. It is meant for two things: finding out why a
session went wrong, and checking later, offline, whether a different call would have been accepted.

It is off by default. It sends nothing anywhere and has no network code.

## Switch it on

```json
{"recorder": "on"}
```

in `.penelope/config.json`. Any other value, and a missing key, means off. With it off, no file or folder is created.

## What is written

`.penelope/recorder/<session>.jsonl` (an ACP session writes to its own file, a process without a session name to `main-<pid>.jsonl`), mode 0600 (folder 0700) on Unix. One JSON line per tool call, one line per
turn. A step line:

```json
{"step": 2, "t": 1796167586, "turn": 1, "tool": "write", "args": {"path": "b.txt"}, "ok": false,
 "level": 1, "result_sha256": "a988...", "bytes": 38, "fail": {"kind": "schema", "detail": "NOT run. E_REQ text: ..."}}
```

- `result_sha256` points to `.penelope/recorder/results/<sha256>`, a copy of the result with mode 0600 (folder 0700).
  Every result goes there, whatever its size. A result under 512 bytes is also written inline as `result`.
- `level` is the origin level of the result.
- `fail` is `null` or `{kind, detail}`. Kinds: `schema` (the Eurykleia gate refused the call), `test` (the test command
  after a write or edit failed, or `verify_fix` came back red), `screen` (a `screen` call failed), `gate` (a
  refusal by a security rule such as `E:TaintedSink` or a privacy policy rule; never a checkpoint, `verify` answers 3), `tool_error` (any other call with `ok` false, and a call with `ok` true whose text starts with an error prefix, see below).
- Secrets are replaced by `[redacted]` before the line is written: header and argument names such as Authorization,
  Cookie, token, secret, password and api_key, bearer and basic values, well-known token prefixes, and anything the
  privacy filter masks. Results and user text pass the privacy filter before they are stored.

A turn line comes first in each turn: `{"turn": n, "t": ..., "user": "<text, at most 4000 characters>",
"git_head": "<HEAD or null>", "dirty": false}`.

The cost is one append per call. After the first call of a process, no earlier line is read.

Both ways into a tool record, each call once. The recording sits at the end of `tools::dispatch_retry_plain`, which the
model loops reach through `dispatch_retry` and the MCP server reaches directly. A `claude -p` turn (backend `claude-cli`)
starts a new `penelope mcp serve` per turn. That process has no `_session`: it takes the session id from the live turn
file (`gates::live_session`), and it opens a turn line when the live file carries a new `seq` (`refresh_live` returns the
user text). Its step counter and turn counter continue from the file, so the numbers run on across processes.
Without a live turn file (the server started by hand) the process writes to `main-<pid>.jsonl`.

Error prefixes. Tools often answer a failure as `ok: true` with a text that explains it. `fail_of` reads the first words
of that text and, for these prefixes only, writes `fail: {kind: "tool_error"}` (`screen` for the tool `screen`):

| Prefix | Example |
|---|---|
| `error:` (any case) | `error: pathspec 'x' did not match` |
| `NOT ` | `NOT run. ...`, `NOT written: ...`, `NOT read. ...`, `NOT changed. ...` |
| `E:` and a capital letter | `E:HandleGone $h1: ...` |
| `cannot ` | `cannot read a.txt: No such file or directory` |
| `the command could not start` | `the command could not start: ...` |
| `STOPPED:` | `run` killed the command at its limit |
| `exit code N`, N other than 0, first line of `run` only | `exit code 1`, `exit code 127. 80 lines of output ...` |

The kinds `schema`, `test` and `gate` are tested first, so a refusal by a security rule stays a `gate`. No word is
searched in the body: a test log that prints "error" with `exit code 0` is no failure. A tool that fails in a way no
prefix names still shows `fail: null`.

## Read it back

```
penelope replay sessions
penelope replay show SESSION [--until STEP]
penelope replay checkpoints [--session S] [--out FILE] [--owner]
penelope replay verify --checkpoint FILE --call JSON [--index N]
```

None of them opens a connection or runs a tool. `penelope replay ID --model MODEL` is the older command for eval runs
and is unchanged.

- `sessions` lists the recordings with the number of steps and failures.
- `show` prints the steps up to STEP. Results come from the recorder's own copies; a missing one is marked.
- `checkpoints` writes one JSON line per failed step: `session`, `step`, `request` (the user text of the turn),
  `prior` (the earlier calls of the turn with arguments, result excerpt up to 2000 characters and sha256),
  `failed_call`, `fail`, `tools` (name, description and input schema of the tools that occur), `git_head` and `source`. The export is
  named "checkpoints for offline analysis". `source` is `local`; with `--owner` it is `owner`.
- `verify` checks an alternative call against a checkpoint. `--call` is `{"tool": "...", "args": {...}}`. It prints one
  line `{"ok": bool, "reason": "..."}`. Exit codes:

| Exit | Meaning |
|---|---|
| 0 | The tool is known, the arguments meet its schema, the call is not the failed call, and where the same tool and arguments occur in the recording, they worked there. |
| 1 | Refused. The reason names the check that failed. |
| 2 | Usage error or unreadable file. |
| 3 | Everything offline passes, but the failure was a failed test run. Only a test run can settle that, so the exit is never 0 (`"reason": "needs a test run"`). Also 3 for a checkpoint of kind `gate`: a refused security rule is not repaired. |

What `verify` cannot know: whether the alternative call would have solved the task. Exit 0 says the call is well formed
and not known to be bad.

## Files

The recording holds the text of your work. Keep it on your machine and delete the folder `.penelope/recorder` when you
no longer need it.
