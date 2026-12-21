// Run with: node --test "apps/desktop/tests/ui/*.test.js"
const test = require("node:test");
const assert = require("node:assert/strict");
const VideoRecv = require("../../ui/video_recv.js");

function batch(...frames) {
  const total = frames.reduce((n, f) => n + 4 + f.length, 0);
  const out = new Uint8Array(total);
  const view = new DataView(out.buffer);
  let at = 0;
  for (const f of frames) {
    view.setUint32(at, f.length, true);
    out.set(f, at + 4);
    at += 4 + f.length;
  }
  return out;
}

test("a pulled batch splits into its frames, in order", () => {
  const frames = VideoRecv.unpack(batch(Uint8Array.of(1, 2, 3), Uint8Array.of(4), Uint8Array.of()));
  assert.deepEqual(frames.map((f) => [...f]), [[1, 2, 3], [4], []]);
  assert.deepEqual(VideoRecv.unpack(new Uint8Array(0)), []);
});

test("a cut-short frame at the end of a batch is left out", () => {
  const whole = batch(Uint8Array.of(1, 2), Uint8Array.of(3, 4, 5));
  const frames = VideoRecv.unpack(whole.subarray(0, whole.length - 1));
  assert.deepEqual(frames.map((f) => [...f]), [[1, 2]]);
});

test("a burst of frames doesn't reset the decoder", () => {
  // A batch of 20 frames lands at once: behind, but only for a moment.
  let state = VideoRecv.behind(20, null, 1000);
  assert.equal(state.reset, false);
  assert.equal(state.since, 1000);
  state = VideoRecv.behind(25, state.since, 1100);
  assert.equal(state.reset, false);
  // It caught up.
  state = VideoRecv.behind(1, state.since, 1150);
  assert.deepEqual(state, { reset: false, since: null });
});

test("a decoder that stays behind starts over", () => {
  let state = VideoRecv.behind(12, null, 0);
  state = VideoRecv.behind(12, state.since, 900);
  assert.equal(state.reset, false);
  state = VideoRecv.behind(12, state.since, 1001);
  assert.equal(state.reset, true);
});

test("a decoder hopelessly behind starts over at once", () => {
  assert.equal(VideoRecv.behind(90, null, 0).reset, true);
});
