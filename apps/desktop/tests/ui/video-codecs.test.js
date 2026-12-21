// Run with: node --test "apps/desktop/tests/ui/*.test.js"
const test = require("node:test");
const assert = require("node:assert/strict");
const VideoCodecs = require("../../ui/video_codecs.js");

const codecs = (list) => list.map((c) => `${c.base.codec} ${c.hw}`);

test("alone, AV1 and H.265 on the GPU come before H.264", () => {
  const list = codecs(VideoCodecs.candidates(1920, 1080, 60, null));
  assert.equal(list[0], "av01.0.09M.08 prefer-hardware");
  assert.equal(list[1], "hvc1.1.6.L123.B0 prefer-hardware");
  assert.equal(list[2], "avc1.64002A prefer-hardware");
  // Never AV1 or H.265 in software.
  assert.ok(!list.some((c) => /^(av01|hvc1).*no-preference/.test(c)));
});

test("a codec a friend can't decode isn't tried", () => {
  const list = codecs(VideoCodecs.candidates(1920, 1080, 30, ["hvc1", "avc1", "vp8"]));
  assert.equal(list[0], "hvc1.1.6.L120.B0 prefer-hardware");
  assert.ok(!list.some((c) => c.startsWith("av01")));
  const old = codecs(VideoCodecs.candidates(1920, 1080, 30, ["avc1", "vp8"]));
  assert.equal(old[0], "avc1.640028 prefer-hardware");
});

test("a friend who decodes nothing we make still gets H.264", () => {
  const list = codecs(VideoCodecs.candidates(1280, 720, 30, ["xyz"]));
  assert.ok(list.length > 0);
  assert.ok(list.every((c) => c.startsWith("avc1")));
});

test("levels follow the pixel rate", () => {
  const first = (w, h, fps) => VideoCodecs.candidates(w, h, fps, ["av01"])[0].base.codec;
  assert.equal(first(1920, 1080, 30), "av01.0.08M.08");
  assert.equal(first(2560, 1440, 60), "av01.0.12M.08");
});

test("codec families are what friends' apps name", () => {
  assert.equal(VideoCodecs.family("av01.0.08M.08"), "av01");
  assert.equal(VideoCodecs.family("hev1.1.6.L120.B0"), "hvc1");
  assert.equal(VideoCodecs.family("vp8"), "vp8");
  assert.ok(VideoCodecs.allows(null, "av01.0.08M.08"));
  assert.ok(!VideoCodecs.allows(["avc1"], "av01.0.08M.08"));
});

test("AV1 and H.265 get a smaller share of H.264's bitrate", () => {
  assert.equal(VideoCodecs.bitrateShare("avc1.64002A"), 1);
  assert.equal(VideoCodecs.bitrateShare("vp8"), 1);
  assert.ok(VideoCodecs.bitrateShare("av01.0.09M.08") < VideoCodecs.bitrateShare("hvc1.1.6.L123.B0"));
  assert.ok(VideoCodecs.bitrateShare("hvc1.1.6.L123.B0") < 1);
  assert.equal(VideoCodecs.bitrateShare("hev1.1.6.L123.B0"), VideoCodecs.bitrateShare("hvc1.1.6.L123.B0"));
});

test("the likely share is the best GPU codec everyone decodes", () => {
  const gpu = ["av01", "hvc1"];
  assert.equal(VideoCodecs.likelyShare(null, gpu), VideoCodecs.bitrateShare("av01"));
  assert.equal(VideoCodecs.likelyShare(["hvc1", "avc1"], gpu), VideoCodecs.bitrateShare("hvc1"));
  assert.equal(VideoCodecs.likelyShare(["avc1", "vp8"], gpu), 1);
  assert.equal(VideoCodecs.likelyShare(null, []), 1);
});
