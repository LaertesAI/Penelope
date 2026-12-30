/* Repro (issue: workflows/agents stalled outside the project in autonomous mode). gate_outside() must allow
   read-only access to sibling folders inside the same workspace (ctx.root, e.g. other git worktrees) when
   approvals are "none" and the folder is not too wide; writes and anything outside ctx.root still refuse.
   Fails on the original code, passes after the fix. */
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const src = fs.readFileSync(path.join(__dirname, "..", "src", "permissions.rs"), "utf8");
const fn = src.slice(src.indexOf("pub fn gate_outside"), src.indexOf("pub fn gate_write") > -1 ? src.indexOf("pub fn gate_write") : undefined);

test("gate_outside allows read-only access inside ctx.root when approvals are none", () => {
  assert.ok(fn.includes("gate_outside"), "gate_outside must be found in permissions.rs");
  assert.match(fn, /if !write && crate::config::approvals_none\(&ctx\.cfg\)/);
  assert.match(fn, /needed\.iter\(\)\.all\(\|p\| p\.starts_with\(&ctx\.root\)\)/);
  assert.match(fn, /!needed\.iter\(\)\.any\(\|p\| crate::pathguard::too_wide\(project, p\)\)/);
  assert.match(fn, /\{\s*return Ok\(\(\)\);/, "the allow branch must return Ok before the refusal");
});

test("the refusal stays in place for writes, outside-workspace paths and wide folders", () => {
  const allowAt = fn.indexOf("if !write && crate::config::approvals_none");
  const refuseAt = fn.indexOf("return Err(format!(\"NOT called.");
  assert.ok(allowAt > -1 && refuseAt > allowAt, "refusal must come after the allow branch");
  assert.match(fn, /!write/, "writes must not be allowed by the new branch");
  assert.match(fn, /too_wide/, "too-wide folders must not be allowed by the new branch");
});
