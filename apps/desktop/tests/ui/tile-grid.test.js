// Run with: node --test "apps/desktop/tests/ui/*.test.js"
const test = require("node:test");
const assert = require("node:assert/strict");
const TileGrid = require("../../ui/tile-grid.js");

const one = { w: 1, h: 1 };
const big = { w: 2, h: 2 };

test("small tiles fill rows in order", () => {
  assert.equal(TileGrid.rowsFor([one, one, one, one, one], 2), 3);
  assert.equal(TileGrid.rowsFor([one, one, one], 3), 1);
});

test("a large tile leaves room beside it for small ones", () => {
  // big big a
  // big big b
  // c
  assert.equal(TileGrid.rowsFor([big, one, one, one], 3), 3);
  assert.equal(TileGrid.rowsFor([big, one, one], 3), 2);
});

test("small tiles after a gap fill it, as CSS dense packing does", () => {
  // a . .   then a 2x1 doesn't fit beside a in 2 columns,
  // w w     so it goes below and the next small tile fills the gap.
  // b
  assert.equal(TileGrid.rowsFor([one, { w: 2, h: 1 }, one], 2), 2);
});

test("spans wider than the grid are clamped to it", () => {
  assert.deepEqual(TileGrid.clampSpan({ w: 4, h: 2 }, 2), { w: 2, h: 2 });
  assert.equal(TileGrid.rowsFor([{ w: 4, h: 1 }, one], 1), 2);
});

test("a wide box puts tiles side by side, a tall one stacks them", () => {
  const wide = TileGrid.fit({ width: 1600, height: 450, gap: 10, spans: [one, one, one] });
  assert.equal(wide.cols, 3);
  const tall = TileGrid.fit({ width: 600, height: 1800, gap: 10, spans: [one, one, one] });
  assert.equal(tall.cols, 1);
  assert.equal(tall.rows, 3);
});

test("cells are 16:9 and fit inside the box", () => {
  const g = TileGrid.fit({ width: 1000, height: 700, gap: 10, spans: [big, one, one, one, one] });
  assert.ok(Math.abs(g.cellWidth / g.cellHeight - 16 / 9) < 1e-9);
  assert.ok(g.cols * g.cellWidth + (g.cols - 1) * 10 <= 1000 + 1e-9);
  assert.ok(g.rows * g.cellHeight + (g.rows - 1) * 10 <= 700 + 1e-9);
});

test("a box shorter than 16:9 cells narrows the cells instead of stretching them", () => {
  const g = TileGrid.fit({ width: 2000, height: 300, gap: 10, spans: [one, one] });
  assert.equal(g.cols, 2);
  assert.ok(Math.abs(g.cellHeight - 300) < 1e-9);
  assert.ok(Math.abs(g.cellWidth - (300 * 16) / 9) < 1e-9);
});

test("too many tiles for the box keep a usable size and scroll", () => {
  const spans = Array.from({ length: 40 }, () => one);
  const g = TileGrid.fit({ width: 400, height: 300, gap: 10, spans });
  assert.equal(g.cols, 2);
  assert.ok(Math.abs(g.cellHeight - 90) < 1e-9);
  assert.equal(g.rows, 20);
});
