// Run with: node --test "apps/desktop/tests/ui/*.test.js"
const test = require("node:test");
const assert = require("node:assert/strict");
const WindowControls = require("../../ui/window-controls.js");

// A stand-in for a DOM element: `closest` answers from the selectors it
// was told match an ancestor.
function el(matches) {
  return {
    closest(selector) {
      return selector.split(",").some((s) => matches.includes(s.trim())) ? {} : null;
    },
  };
}

test("a press on the bare top bar moves the window", () => {
  assert.equal(WindowControls.startsDrag(el(["[data-window-drag]"])), true);
});

test("a press on a top bar button does not move the window", () => {
  assert.equal(WindowControls.startsDrag(el(["[data-window-drag]", "button"])), false);
});

test("a press outside the top bar does not move the window", () => {
  assert.equal(WindowControls.startsDrag(el([])), false);
  assert.equal(WindowControls.startsDrag(el(["button"])), false);
  assert.equal(WindowControls.startsDrag(null), false);
});
