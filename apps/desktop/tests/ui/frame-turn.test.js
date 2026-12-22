// Turned camera frames (ui/frame-turn.js), with stand-ins for the webview's
// canvas and frames. tests/android checks the pixels in a real one.
const { test } = require("node:test");
const assert = require("node:assert/strict");

const drawn = [];
class Canvas {
  constructor(width, height) {
    Object.assign(this, { width, height });
  }
  getContext() {
    return { drawImage: (...args) => drawn.push(args) };
  }
}
class Frame {
  constructor(canvas, { timestamp }) {
    Object.assign(this, { displayWidth: canvas.width, displayHeight: canvas.height, timestamp, rotation: 0 });
  }
}
Object.assign(globalThis, { OffscreenCanvas: Canvas, VideoFrame: Frame });
const FrameTurn = require("../../ui/frame-turn.js");

const captured = (rotation, displayWidth, displayHeight) => ({
  rotation,
  displayWidth,
  displayHeight,
  timestamp: 42,
  closed: false,
  close() {
    this.closed = true;
  },
});

test("a frame that needs no turning is left alone", () => {
  const frame = captured(0, 1280, 720);
  assert.equal(FrameTurn.create().apply(frame), frame);
  assert.equal(frame.closed, false);
});

test("a sideways frame with a note becomes an upright one without", () => {
  const frame = captured(90, 720, 1280);
  const out = FrameTurn.create().apply(frame);
  assert.deepEqual([out.displayWidth, out.displayHeight, out.rotation, out.timestamp], [720, 1280, 0, 42]);
  assert.deepEqual(drawn.at(-1), [frame, 0, 0, 720, 1280]);
  assert.equal(frame.closed, true);
});

test("turning the phone changes the size it draws at", () => {
  const turn = FrameTurn.create();
  turn.apply(captured(90, 720, 1280));
  const out = turn.apply(captured(180, 1280, 720));
  assert.deepEqual([out.displayWidth, out.displayHeight], [1280, 720]);
});
