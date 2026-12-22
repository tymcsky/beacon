// H.265 picture sizes (ui/hevc-size.js), and that friends' H.265 is decoded
// at its real size: Windows shows it as 1280x720 otherwise.
const test = require("node:test");
const assert = require("node:assert/strict");
const HevcSize = require("../../ui/hevc-size.js");

// Start code and SPS of streams made with x265, by size.
const SPS = {
  "1280x720": "00000142010101600000030090000003000003005da00280802d165959a4932bc05a020000030002000003003c10",
  "720x1280": "00000142010101600000030090000003000003005da005a20050165959a4932bc05a020000030002000003003c10",
  "360x640": "00000142010101600000030090000003000003003fa00b48028165959a4932bc05a020000003002000000303c1",
  "540x960": "00000142010101600000030090000003000003005aa0044200f077e5959a4932bc05a020000003002000000303c1",
  "1920x1080": "000001420101016000000300900000030000030078a003c08010e596566924caf0168080000003008000000f04",
};
const VPS = [0, 0, 0, 1, 0x40, 1, 0x0c, 1];
const PICTURE = [0, 0, 1, 0x26, 1, 0xaf, 9, 9];
const keyframe = (size) => Uint8Array.from([...VPS, 0, ...Buffer.from(SPS[size], "hex"), ...PICTURE]);
const name = (s) => s && `${s.width}x${s.height}`;

test("a keyframe says its size, without the padding", () => {
  for (const size of Object.keys(SPS)) assert.equal(name(HevcSize.read(keyframe(size))), size);
});

test("an SPS with temporal layers still says its size", () => {
  const num = (v) => {
    const b = (v + 1).toString(2);
    return "0".repeat(b.length - 1) + b;
  };
  const ones = (n) => "1".repeat(n); // no zeros, so nothing needs escaping
  // Three layers: the first says its profile and level, the second its level.
  const layers = "11" + "01" + "00".repeat(6) + ones(88 + 8) + ones(8);
  const bits = "0000" + "010" + "1" + ones(96) + layers + num(0) + num(1) + num(720) + num(1280) + "0" + ones(16);
  const bytes = bits.match(/.{8}/g).map((b) => parseInt(b, 2));
  assert.equal(name(HevcSize.read(Uint8Array.from([0, 0, 1, 0x42, 1, ...bytes]))), "720x1280");
});

test("frames without a size, cut short or broken give none", () => {
  assert.equal(HevcSize.read(Uint8Array.from(PICTURE)), null);
  assert.equal(HevcSize.read(new Uint8Array(0)), null);
  const whole = Uint8Array.from(Buffer.from(SPS["720x1280"], "hex"));
  for (let n = 0; n < 24; n++) assert.equal(HevcSize.read(whole.subarray(0, n)), null);
  assert.equal(HevcSize.read(Uint8Array.from([0, 0, 1, 0x42, 1, ...new Array(300).fill(0)])), null);
});

// Plays camera frames from a friend; returns what the decoder was asked.
async function play(codec, frames) {
  const asked = [];
  class Decoder {
    decodeQueueSize = 0;
    state = "configured";
    configure(config) {
      asked.push(config.codedWidth ? `${config.codedWidth}x${config.codedHeight}` : "no size");
    }
    decode(chunk) {
      asked.push(chunk.type);
    }
    close() {}
  }
  class Chunk {
    constructor(init) {
      Object.assign(this, init);
    }
  }
  const parts = frames.map((frame) => {
    const out = new Uint8Array(42 + frame.data.length);
    out[33] = frame.key ? 1 : 0;
    out.set(frame.data, 42);
    const len = new Uint8Array(4);
    new DataView(len.buffer).setUint32(0, out.length, true);
    return [...len, ...out];
  });
  let calling = true;
  const invoke = async () => {
    // Left the call by the next pull.
    setImmediate(() => (calling = false));
    return Uint8Array.from(parts.splice(0).flat()).buffer;
  };
  Object.assign(globalThis, {
    HevcSize,
    VideoEncoder: class {},
    VideoDecoder: Decoder,
    EncodedVideoChunk: Chunk,
    uiLog: () => {},
    call: async () => {},
    window: { __TAURI__: { core: { invoke } } },
  });
  delete require.cache[require.resolve("../../ui/video_recv.js")];
  const VideoRecv = require("../../ui/video_recv.js");
  let pulls = 0;
  const recv = VideoRecv.create({ codecOf: () => codec, inCall: () => calling && pulls++ < 2, canvasFor: () => null });
  await recv.pull();
  return asked;
}

test("an H.265 decoder is told each new size, right before its keyframe", async () => {
  const key = (size) => ({ key: true, data: keyframe(size) });
  const delta = { key: false, data: Uint8Array.from(PICTURE) };
  const asked = await play("hvc1.1.6.L120.B0", [
    key("1280x720"),
    delta,
    key("720x1280"), // the phone was turned
    key("720x1280"),
    key("360x640"), // a weaker link
  ]);
  assert.deepEqual(asked, ["no size", "1280x720", "key", "delta", "720x1280", "key", "key", "360x640", "key"]);
});

test("other codecs' decoders find the size themselves", async () => {
  assert.deepEqual(await play("avc1.640028", [{ key: true, data: keyframe("720x1280") }]), ["no size", "key"]);
});
