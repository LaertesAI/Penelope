# Plan V2: DeepSeek Integration & 100% Protocol Hardening

Written for autonomous execution on the `feat/deepseek-v2-protocols` branch in `Laertes/penelope`.
Every package below is grounded in existing modules in `core/src/` and `cli/src/` and targets 100% protocol conformance, edge-case coverage, and DeepSeek reliability.

## Execution Rules

1. **Start immediately without unnecessary questions.** Work package by package in order (`P1` -> `P2` -> `P3` -> `P4`). Only ask if a destructive ambiguity arises.
2. **Branch & git hygiene:** Work exclusively on the active feature branch (`feat/deepseek-v2-protocols`). NEVER commit directly on `main`, NEVER `git push`, and stage explicit file paths before committing.
3. **Verification gate per package:** Run both:
   - `cargo test </dev/null`
   - `cargo clippy --workspace --all-targets </dev/null`
   before committing each package. Never report a package as done with failing tests or unverified assumptions.
4. **Honest logging:** Append a concise summary to `docs/DEVLOG.md` after each package with exact commit hash, files touched, observed test counts, and remaining gaps if any.

---

## Package 1: Mitos v0/v1/v2 & Mitos Bridge to 100%

Target files: `core/src/mitos.rs`, `core/src/mitosbridge.rs`, `core/src/attach.rs`, `core/src/mcp.rs`

### Gaps & Work Items
1. **Version negotiation & capability edge cases (`core/src/mitos.rs`, `core/src/attach.rs`):**
   - Audit `announced`, `attachments_announced`, `manifest`, `manifest_v0`, `index_entry`, and `list_hash` for strict handling of missing/malformed `capabilities.experimental["laertes/mitos"]` and `capabilities.extensions["laertes/mitos"]`, version `0` vs `1` vs future version fields, and empty or unicode-heavy tool descriptions (`INDEX_DESCRIPTION` boundary clipping without splitting multi-byte UTF-8).
   - Ensure `_meta["laertes/mitos"].listHash` and `_meta["laertes/mitos"].l` (origin level `0..=3`, Research Paper 35 Kerkis) are preserved across both `tools/list` and `mitos/describe`, plus attachment chunk range boundary checks (`mitos/fetch` offset/length, out-of-range handling, TTL/cleanup).
2. **Mitos Bridge 100% (`core/src/mitosbridge.rs`):**
   - Audit all frame encoding/decoding, trailing-bytes handling, truncated frames, unknown message types, sequence/correlation ID mismatches, backpressure/queue bounds, reconnect/reset paths, and timeout/error propagation.
   - Ensure bridge routing between stdio/socket peers deterministically surfaces structured protocol errors instead of silent drops or panics on malformed payloads.
3. **Tests:**
   - Expand unit + round-trip conformance tests in `mitos.rs`, `mitosbridge.rs`, and `attach.rs` covering v0/v1 negotiation, UTF-8 description slicing, `listHash` tamper detection, large-result `resource_link` + `mitos/fetch` byte ranges, truncated/corrupt bridge frames, trailing garbage bytes, and concurrent/out-of-order messages.

**Done when:** `cargo test -p penelope-core mitos </dev/null`, `cargo test -p penelope-core attach:: </dev/null`, and `cargo clippy --workspace --all-targets </dev/null` pass 100% with new conformance tests.

---

## Package 2: MCP Brief, Persistent MCP Sessions (B05) & Per-Tool Permissions (B06) to 100%

Target files: `core/src/brief.rs`, `core/src/mcpclient.rs`, `core/src/mcp.rs`, `core/src/mcpserv.rs`, `core/src/mcpvet.rs`

### Gaps & Work Items
1. **MCP Brief protocol (`core/src/brief.rs`):**
   - Verify all constraints from `docs/PLAN-DEEPSEEK.md` Section 3.2: extension negotiation (`io.github.laertesai/brief` in `experimental` and `extensions`), `MAX_INLINE` (256 KB), `MAX_ITEM` (4 MB), `MAX_ITEMS` (16), `MAX_TASK` (2000 chars), `CHUNK` (96 KB) upload via `brief_put`, SHA-256 verification on inline & uploaded items, path/host confinement, `brief_id` tracking, and deterministic `brief_check` validation errors.
   - Cover remaining checks: TTL/expiry or cleanup of uploaded chunk state, invalid base64 / mismatched SHA-256 / out-of-order chunks, symlinks escaping `brief.roots`, and MIME detection edge cases.
   - Ensure foreign MCP servers without the announced extension receive arguments completely untouched.
2. **Stateful MCP client & per-tool permissions (`core/src/mcpclient.rs`, B05/B06):**
   - Audit session pooling so repeated calls to the same MCP server reuse the live process/connection cleanly, handle crashed child respawn + timeout recovery without zombie processes, and enforce per-tool `allow` / `ask` / `deny` rules consistently for both API models and native CLI paths.
3. **Tests:**
   - Add exhaustive unit tests for `brief.rs` (inline/data/upload/uri, chunk reassembly, hash mismatch, root escape refusal, foreign server pass-through) and `mcpclient.rs` (stateful counter reuse across calls, crash recovery, per-tool allow/deny enforcement).

**Done when:** `cargo test -p penelope-core brief:: </dev/null`, `cargo test -p penelope-core mcp </dev/null`, and `cargo clippy --workspace --all-targets </dev/null` pass 100%.

---

## Package 3: ACP, Loom, LTP / COAA / Panto & Messages-API Protocol Hardening to 100%

Target files: `core/src/acp.rs`, `core/src/loom.rs`, `core/src/triangle/`, `core/src/cloud.rs`, `core/src/api.rs`

### Gaps & Work Items
1. **ACP JSON-RPC 2.0 (`core/src/acp.rs`):**
   - Verify line-delimited JSON AND `Content-Length` header framing (switching dynamically, malformed headers, partial/oversized frames, invalid JSON-RPC `id`/`method`).
   - Verify `initialize`, `session/new`, `session/prompt`, `session/cancel` (timely cancellation without response corruption), `session/update`, and `shutdown` + request/response routing via `Protocol::request` / `deliver` including timeout cleanup of `pending` entries.
2. **Triangle / COAA / Panto / LTP & Cloud Messages-API (`core/src/triangle/`, `core/src/loom.rs`, `core/src/cloud.rs`):**
   - Inspect all sub-modules in `core/src/triangle/` and `core/src/loom.rs` for protocol state-machine gaps, partial stream recovery, idempotency header handling (`cloud.rs` Messages-API gateway), structured error mapping, and deterministic serialization round-trips.
3. **Tests:**
   - Add piped/in-memory protocol tests for `acp.rs` (both `Lines` and `Headers` framing, cancel during active request, invalid JSON-RPC error codes, timeout cleanup) and triangle/loom/cloud round-trip + failure-mode tests.

**Done when:** `cargo test -p penelope-core acp:: </dev/null`, `cargo test -p penelope-core triangle </dev/null`, `cargo test -p penelope-core loom </dev/null`, `cargo test -p penelope-core cloud:: </dev/null`, and `cargo clippy --workspace --all-targets </dev/null` pass 100%.

---

## Package 4: DeepSeek Provider, Streaming Tool Calls & Remaining Open Backlog

Target files: `core/src/llm.rs`, `core/src/llmstream.rs`, `core/src/providers.rs`, `core/src/eurykleia.rs`, `core/src/cost.rs`, `core/src/calibrate.rs`

### Gaps & Work Items
1. **DeepSeek multi-turn `reasoning_content` & streaming SSE resilience (`core/src/llm.rs`, `core/src/llmstream.rs`):**
   - Verify `reasoning_content` on DeepSeek assistant tool-call messages is preserved accurately across tool-use continuation turns within a task (DeepSeek API rejects or degrades multi-step tool calls when `reasoning_content` is stripped mid-turn), and cleared appropriately if needed across user turns.
   - Verify SSE streaming deltas in `llmstream.rs` handle fragmented UTF-8 / JSON argument chunks, multiple parallel `tool_calls` indices (`index: 0, 1, ...`), `[DONE]` termination with missing trailing newline, usage extraction (`prompt_cache_hit_tokens` / `cached_tokens` -> `cost.rs`), and mid-stream HTTP errors cleanly.
2. **Provider & Eurykleia parity (`core/src/providers.rs`, `core/src/eurykleia.rs`, `core/src/calibrate.rs`):**
   - Ensure OpenCode / DeepSeek / Muse Spark effort validation, pricing metadata, and Eurykleia repair coverage handle edge cases cleanly (nested arrays of objects, optional null fields vs missing required fields).
   - Check remaining open non-endpoint items in `docs/PLAN-DEEPSEEK.md` and `docs/FEATURES-BUGS.md` and resolve quick low-risk hygiene wins (without fabricating any unconfigured server endpoints).
3. **Full Suite Verification & Final DEVLOG:**
   - Run full workspace suite: `cargo test --workspace </dev/null` and `cargo clippy --workspace --all-targets </dev/null`.
   - Record all test counts, commit hashes, and remaining external blockers (e.g., live Laertes cloud endpoints / Windows+macOS hardware CI) in `docs/DEVLOG.md`.
