/* Reproduction from the issue (30.12.): "Baue das bitte direkt in den Harness ein, dass immer zuerst die Graphen
   verwendet werden." look_rule() must mandate the project graph (graph_locate/repo_map + nostos_fetch) first and
   demote grep/find to unindexed text / last resort. Fails on the original wording, passes after the fix. */
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const src = fs.readFileSync(path.join(__dirname, "..", "src", "backend.rs"), "utf8");
const fn = src.slice(src.indexOf("pub fn look_rule"), src.indexOf("pub fn clarify_rule"));

test("look_rule mandates the project graph first, grep/find only as fallback", () => {
  assert.match(fn, /Code first via the project graph/);
  assert.match(fn, /graph_locate/);
  assert.match(fn, /repo_map/);
  assert.match(fn, /nostos_fetch/);
  assert.match(fn, /grep\/find only for text the graph does not index/);
});