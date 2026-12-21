// Run with: node --test "apps/desktop/tests/ui/*.test.js"
const test = require("node:test");
const assert = require("node:assert/strict");

// From main.js, which the picker uses for what someone is doing.
globalThis.statusLine = (st) => (st.game ? `Playing ${st.game}` : "");
const NewMessage = require("../../ui/new-message.js");

const online = { availability: "online" };
const people = [
  { id: "1", name: "Alice", servers: ["Squad"], status: online },
  { id: "2", name: "Danielle", servers: ["Minecraft Crew"], status: online },
  { id: "3", name: "Dave", servers: ["Squad", "Minecraft Crew"], status: null },
  { id: "4", name: "Carol", servers: ["Ranked Nights"], status: null },
];
const names = (list) => list.map((p) => p.name);

test("an empty search shows everyone, as given", () => {
  assert.deepEqual(names(NewMessage.match(people, "  ")), ["Alice", "Danielle", "Dave", "Carol"]);
});

test("search ignores case and puts names that start with it first", () => {
  assert.deepEqual(names(NewMessage.match(people, "DA")), ["Danielle", "Dave"]);
  assert.deepEqual(names(NewMessage.match(people, "e")), ["Alice", "Danielle", "Dave", "Carol"]);
  assert.deepEqual(names(NewMessage.match(people, "ol")), ["Carol"]);
});

test("search finds people by a Beacon you share", () => {
  assert.deepEqual(names(NewMessage.match(people, "minecraft")), ["Danielle", "Dave"]);
});

test("the line under a name says what they're doing", () => {
  assert.equal(NewMessage.subLine({ status: null }), "Offline");
  assert.equal(NewMessage.subLine({ status: online }), "Online");
  assert.equal(NewMessage.subLine({ status: { availability: "online", game: "Rocket League" } }), "Playing Rocket League");
});
