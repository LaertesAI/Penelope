/* Reproduction from the issue (30.12.): workflows died with "stopped after 80 rounds of tool calls"
   (review-fix-10, design-polish-10, autonomous-blobs-10). The default tool-round cap for workflow agents in
   core/src/clusters.rs is raised from 80 to 200 (configurable via workflows.max_rounds).
   Fails on the original code and passes after the fix. */
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const src = fs.readFileSync(path.join(__dirname, "..", "src", "clusters.rs"), "utf8");

test("workflow agents get 200 tool rounds by default (review runs failed at 80)", () => {
  assert.match(src, /workflows"\]\["max_rounds"\]/, "max_rounds stays configurable");
  assert.match(src, /unwrap_or\(200\)/, "default raised from 80 to 200");
});