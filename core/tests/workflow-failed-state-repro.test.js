/* Reproduction from the issue (30.12.): workflow runs died with "stopped after 20 rounds of tool calls" and a
   failed run stayed "open" in `workflow runs` (no failed state, no feedback, no restart). The fix raises the
   workflow agent rounds to 80 (configurable via workflows.max_rounds) and makes a failed run write result.json
   with ok:false, which runs()/live_runs() report as "failed". This source test fails on the original code and
   passes after the fix. */
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const read = (f) => fs.readFileSync(path.join(__dirname, "..", "src", f), "utf8");

test("workflow agents no longer stop at the hard 20 tool rounds (default 80, configurable)", () => {
  const src = read("clusters.rs");
  const call = src.match(/run_model\(ctx, &c, &part, system, prompt, [^,]+, cancel, limits, &watch\)/);
  assert.ok(call, "the workflow run_model call exists");
  assert.doesNotMatch(call[0], /prompt, 20,/, "no hardcoded 20-round cap any more");
  assert.match(src, /workflows"\]\["max_rounds"\]/, "workflows.max_rounds can override the limit");
  assert.match(src, /unwrap_or\(80\)/, "the default is 80 rounds");
});

test("a failed run writes result.json with ok:false and runs()/live_runs() report failed", () => {
  const src = read("workflows.rs");
  const evalAt = src.indexOf("eval_ast_with_scope");
  assert.ok(evalAt > 0, "eval_ast_with_scope call exists");
  const fail = src.slice(src.indexOf("Err(e) => {", evalAt), src.indexOf("return Err(msg);", evalAt));
  assert.ok(fail.length > 0, "failure arm exists");
  assert.match(fail, /result\.json/, "the error path writes result.json");
  assert.match(fail, /"ok": false/, "with ok:false");

  const runsAt = src.indexOf("pub fn runs(ctx: &Ctx)");
  const runs = src.slice(runsAt, src.indexOf("pub fn status(", runsAt));
  assert.match(runs, /"failed"/, "runs() has a failed state");
  assert.match(runs, /v\["ok"\]\.as_bool\(\)/, "runs() reads the ok field of result.json");

  const liveAt = src.indexOf("pub fn live_runs(");
  const live = src.slice(liveAt, runsAt);
  assert.match(live, /"failed"/, "live_runs() reports failed");
  assert.match(live, /v\["ok"\]\.as_bool\(\)\s*==\s*Some\(false\)/, "live_runs() reads ok:false");
});