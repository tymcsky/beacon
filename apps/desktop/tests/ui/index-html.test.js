// Checks on the page itself. Scripts look elements up by id, so a repeated
// id quietly opens or fills the wrong one.

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

test("no id is used twice", () => {
  const html = fs.readFileSync(path.join(__dirname, "../../ui/index.html"), "utf8");
  const ids = [...html.matchAll(/\sid="([^"]+)"/g)].map((m) => m[1]);
  assert.ok(ids.length > 100);
  assert.deepEqual(ids.filter((id, i) => ids.indexOf(id) !== i), []);
});
