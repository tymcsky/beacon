// The picture size of an H.265 stream, read from its keyframes.
//
// Chromium's H.265 decoder on Windows squeezes or crops every picture into
// 1280x720 unless it is told the real size. What a friend says about their
// track won't do: they send smaller versions of it too, and change size as
// their link allows. The stream itself always says (in its SPS).
//
// Loaded before video_recv.js, which uses it.

const HevcSize = (() => {
  const SPS = 33;
  // Enough of the SPS to reach the size, however it is padded.
  const SPS_BYTES = 256;
  // Larger is a broken or hostile stream.
  const MAX_SIDE = 8192;

  // The first SPS of an Annex B frame, without its header and the bytes put
  // in to keep start codes unique; null if there is none.
  function findSps(u8) {
    for (let i = 0; i + 5 < u8.length; i++) {
      if (u8[i] !== 0 || u8[i + 1] !== 0 || u8[i + 2] !== 1) continue;
      if (((u8[i + 3] >> 1) & 0x3f) === SPS) return unescape(u8.subarray(i + 5, i + 5 + SPS_BYTES));
    }
    return null;
  }

  function unescape(u8) {
    const out = [];
    let zeros = 0;
    for (const b of u8) {
      if (zeros >= 2 && b === 3) {
        zeros = 0;
        continue;
      }
      zeros = b === 0 ? zeros + 1 : 0;
      out.push(b);
    }
    return out;
  }

  // Reads fixed and variable (Exp-Golomb) numbers; throws past the end.
  function bitReader(bytes) {
    let at = 0;
    const bit = () => {
      if (at >> 3 >= bytes.length) throw new RangeError("SPS cut short");
      const b = (bytes[at >> 3] >> (7 - (at & 7))) & 1;
      at++;
      return b;
    };
    const bits = (n) => {
      let v = 0;
      for (let i = 0; i < n; i++) v = v * 2 + bit();
      return v;
    };
    const ue = () => {
      let zeros = 0;
      while (!bit()) if (++zeros > 31) throw new RangeError("bad number in SPS");
      return 2 ** zeros - 1 + bits(zeros);
    };
    return { bits, ue, skip: (n) => void (at += n) };
  }

  // Profile and level, for the stream and each of its temporal layers.
  function skipProfile(r, subLayers) {
    r.skip(96);
    if (!subLayers) return;
    const has = [];
    for (let i = 0; i < 8; i++) has.push([r.bits(1), r.bits(1)]);
    for (const [profile, level] of has.slice(0, subLayers)) r.skip(profile * 88 + level * 8);
  }

  function parse(sps) {
    const r = bitReader(sps);
    r.skip(4);
    const subLayers = r.bits(3);
    r.skip(1);
    skipProfile(r, subLayers);
    r.ue(); // id
    const chroma = r.ue();
    if (chroma === 3) r.skip(1);
    let width = r.ue();
    let height = r.ue();
    if (r.bits(1)) {
      // Padding to whole blocks, in chroma samples.
      const [x, y] = [chroma === 1 || chroma === 2 ? 2 : 1, chroma === 1 ? 2 : 1];
      width -= (r.ue() + r.ue()) * x;
      height -= (r.ue() + r.ue()) * y;
    }
    return { width, height };
  }

  /**
   * The size to show a keyframe at, or null when it doesn't say.
   * @param {Uint8Array} frame
   * @returns {{ width: number, height: number } | null}
   */
  function read(frame) {
    const sps = findSps(frame);
    if (!sps) return null;
    try {
      const { width, height } = parse(sps);
      const ok = (side) => side > 0 && side <= MAX_SIDE;
      return ok(width) && ok(height) ? { width, height } : null;
    } catch {
      return null;
    }
  }

  return { read };
})();

if (typeof module !== "undefined") module.exports = HevcSize;
