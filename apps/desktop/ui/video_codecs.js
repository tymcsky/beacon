// Picking a video encoder: codec, profile and level for a size and frame
// rate, preferring the GPU, and what we can decode.
//
// AV1 and H.265 take roughly a third to half less bitrate than H.264 for
// the same picture, but only newer GPUs encode them, and not every friend's
// GPU decodes them. So they're used only from a hardware encoder, and only
// when everyone else in the call said they decode them (Rust tells us who
// does); otherwise H.264, which every version of Beacon decodes.
//
// Loaded before video_send.js, which uses it.

const VideoCodecs = (() => {
  // H.264 level by pixel rate: 4.0 to 1080p30, 4.2 to 1080p60, 5.1 above.
  function avcLevel(width, height, fps) {
    const mbs = Math.ceil(width / 16) * Math.ceil(height / 16);
    if (mbs <= 8192 && mbs * fps <= 245_760) return "28";
    if (mbs <= 8704 && mbs * fps <= 522_240) return "2A";
    return "33";
  }

  // AV1 and H.265 levels by luma samples per second: 4.0 to 1080p30, 4.1
  // to 1080p60, 5.0 to 4K30 (enough for 1440p60).
  function newCodecLevel(width, height, fps, levels) {
    const rate = width * height * fps;
    if (rate <= 66_846_720) return levels[0];
    if (rate <= 133_693_440) return levels[1];
    return levels[2];
  }

  // AV1 Main, 8 bit; H.265 Main, Annex B like our H.264.
  function newCodecsFor(width, height, fps) {
    const av1 = newCodecLevel(width, height, fps, ["08", "09", "12"]);
    const hevc = newCodecLevel(width, height, fps, ["120", "123", "150"]);
    return [{ codec: `av01.0.${av1}M.08` }, { codec: `hvc1.1.6.L${hevc}.B0`, hevc: { format: "annexb" } }];
  }

  function codecsFor(width, height, fps) {
    const level = avcLevel(width, height, fps);
    return [
      { codec: `avc1.6400${level}`, avc: { format: "annexb" } }, // High
      { codec: `avc1.4D00${level}`, avc: { format: "annexb" } }, // Main
      { codec: `avc1.42E0${level}`, avc: { format: "annexb" } }, // Constrained Baseline
      { codec: "vp8" },
    ];
  }

  // The codec family friends' apps name: the part before the first dot.
  function family(codec) {
    const f = codec.split(".")[0];
    return f === "hev1" ? "hvc1" : f;
  }

  // The share of H.264's bitrate a codec needs for about the same picture.
  // Our auto ceilings are tuned for realtime H.264; GPU AV1 and H.265
  // encoders get there with roughly 30-40% and 25-30% fewer bits, so
  // without this they'd spend the saving on detail few would notice
  // instead of on everyone's upload. Kept on the safe side of published
  // hardware-encoder comparisons, so the picture doesn't get worse.
  const BITRATE_SHARE = { av01: 0.7, hvc1: 0.75 };

  function bitrateShare(codec) {
    return BITRATE_SHARE[family(codec)] ?? 1;
  }

  // The newer codec families this GPU encodes, best first, once probed:
  // settings notes use it to quote the upload a share will really take.
  let gpuEncodes = [];

  async function probeEncoders() {
    const out = [];
    for (const base of newCodecsFor(1920, 1080, 60)) {
      const config = { ...base, width: 1920, height: 1080, framerate: 60, bitrate: 4_000_000 };
      try {
        const res = await VideoEncoder.isConfigSupported({ ...config, hardwareAcceleration: "prefer-hardware" });
        if (res.supported) out.push(family(base.codec));
      } catch {
        // not this one
      }
    }
    gpuEncodes = out;
    return out;
  }

  // The bitrate share (see bitrateShare) a new track will most likely get:
  // the best codec our GPU encodes that everyone else decodes. `encodes`
  // defaults to what probeEncoders found.
  function likelyShare(allowed, encodes = gpuEncodes) {
    const best = encodes.find((f) => allows(allowed, f));
    return best ? bitrateShare(best) : 1;
  }

  // Whether everyone else can decode a codec. `allowed` is the families
  // they all decode, or null when nobody else is in the call.
  function allows(allowed, codec) {
    return !allowed || allowed.includes(family(codec));
  }

  // What to try, best first: the newer codecs on the GPU only (a software
  // AV1 encoder would eat the CPU the game needs), then H.264 as before.
  function candidates(width, height, fps, allowed) {
    const out = [];
    for (const base of newCodecsFor(width, height, fps)) out.push({ base, hw: "prefer-hardware" });
    for (const hw of ["prefer-hardware", "no-preference"]) {
      for (const base of codecsFor(width, height, fps)) out.push({ base, hw });
    }
    const ok = out.filter((c) => allows(allowed, c.base.codec));
    // A friend that decodes nothing we make still gets H.264: every version
    // of Beacon decodes it.
    return ok.length ? ok : out.filter((c) => family(c.base.codec) === "avc1");
  }

  // The codec families this webview decodes: AV1 and H.265 only where the
  // GPU does it, so a friend's 1440p60 AV1 doesn't land on our CPU.
  async function decodable() {
    const out = [];
    for (const { codec } of newCodecsFor(1920, 1080, 60)) {
      try {
        const res = await VideoDecoder.isConfigSupported({ codec, hardwareAcceleration: "prefer-hardware" });
        if (res.supported) out.push(family(codec));
      } catch {
        // not this one
      }
    }
    return [...out, "avc1", "vp8"];
  }

  // The first supported encoder config for a track. `want`: width, height,
  // framerate, bitrate, layers (temporal layers wanted), contentHint, and
  // allowed (see allows).
  async function pickEncoderConfig(want) {
    const { width, height, framerate, bitrate, layers, contentHint, allowed = null } = want;
    for (const { base, hw } of candidates(width, height, framerate, allowed)) {
      for (const scalabilityMode of layers ? ["L1T2", undefined] : [undefined]) {
        const config = {
          ...base,
          width,
          height,
          framerate,
          bitrate,
          bitrateMode: "variable",
          latencyMode: "realtime",
          hardwareAcceleration: hw,
        };
        if (scalabilityMode) config.scalabilityMode = scalabilityMode;
        // Newer encoders tune rate control for text vs motion; others ignore it.
        if (contentHint) config.contentHint = contentHint;
        try {
          const res = await VideoEncoder.isConfigSupported(config);
          if (res.supported) return { ...config, ...res.config };
        } catch {
          // not supported in this form; try the next
        }
      }
    }
    throw new Error("This system can't encode video (no WebCodecs encoder).");
  }

  return { pickEncoderConfig, decodable, allows, family, candidates, bitrateShare, probeEncoders, likelyShare };
})();

if (typeof module !== "undefined") module.exports = VideoCodecs;
