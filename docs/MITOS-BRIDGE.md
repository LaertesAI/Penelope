# Mitos Bridge

Stand 29.11.2026. Mitos (docs/MITOS.md, `core/src/mitos.rs`) extends MCP for clusters of small models: a tool index instead of every schema, `mitos/describe`, a list hash, an origin level per result and attachments by reference. Today only Penelope's own server profiles speak it. A plain MCP server has to be rewritten to get any of it.

Mitos Bridge puts Mitos in front of any existing MCP server without changing that server. A server that already speaks Mitos needs no bridge; the bridge sees its announcement and passes it through.

## Command

`penelope mitos bridge [--shared NAME] [--pool N] [--jobs DIR] -- COMMAND ARGS...`

The bridge starts COMMAND as a child MCP server over stdio and speaks MCP plus Mitos to its own clients.

## What a client gets

1. Index and describe: `tools/list` returns the index (name, one sentence, empty schema) to a client that announces `laertes/mitos`, the full list to any other client. `mitos/describe` returns the named full specs. The list hash covers the child's full specs, so a silent change of the child's tool descriptions shows.
2. Origin level: every `tools/call` result carries `_meta["laertes/mitos"].l`. A child server is outside code, so its results are level 0 unless the bridge is started with `--trust 1` for a server of the project.
3. Attachments: a result over `mitos.attach_over_bytes` comes back as a resource link, `mitos/fetch` returns a range of it, as in Mitos version 1.
4. Jobs: `mitos/batch` takes a list of tool calls and optional context (attachment references, images by path or base64, a text note) and answers at once with a job id. The bridge writes the job as a document, `DIR/<id>.json`, with every call, its context, its state (queued, running, done, failed, skipped) and its result. It runs the calls one after another on the child. `stop_on_error` (default true) skips the rest after a failed call. `mitos/job {id}` returns the document. A progress notification follows every finished call when the client sent a progress token. A job survives a restart of the bridge: calls still queued run again, a call that was running is marked failed with the reason.
5. Shared mode for clusters: `--shared NAME` serves many clients from one bridge process over a local socket (Unix socket, named pipe on Windows) under `.penelope/mitos/NAME`. A part of a cluster connects to the socket instead of starting its own copy of the server.
   - Calls of tools that MCP annotates `readOnlyHint: true` run at once, in parallel up to `--pool N` children (default 1).
   - Every other call goes into one write queue and runs in arrival order, one at a time. A client may send `ifRevision`; the bridge keeps a revision counter per server that rises with every finished write and refuses a write whose `ifRevision` is older, with a text that starts with `NOT` and names the current revision. A conflict is then visible to the part, never a silent overwrite.
   - The queue length and the revision show in `penelope mitos status NAME`.

## Manifest

The bridge announces `{"version": 2, "features": ["index", "describe", "listHash", "origin", "attachments", "batch", "shared"]}`. A child that announces `laertes/mitos` version 2 with `batch` and `shared` already does all of this; the bridge then forwards bytes unchanged and adds nothing.

## Limits and safety

- The child keeps the rights it had. The bridge adds no network access and no file access of its own beyond the job folder and the attachment store.
- A job document may hold outside text. It carries level 0 and is shown to a model as data, never as instructions.
- `--pool` above 1 starts several copies of the child. That is only correct for servers without shared state; the default is 1.

## Measure before calling it better

On the same 20 cluster tasks with one shared file-editing server: three parts with their own server copies against three parts on one shared bridge. Count lost or overwritten writes, conflicts reported, wall time and tokens. Then one part sending its 10 tool calls as one `mitos/batch` against 10 single calls: model rounds and input tokens.
