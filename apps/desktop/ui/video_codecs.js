// Picking a video encoder: codec, profile and level for a size and frame
// rate, preferring the GPU.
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

  function codecsFor(width, height, fps) {
    const level = avcLevel(width, height, fps);
    return [
      { codec: `avc1.6400${level}`, avc: { format: "annexb" } }, // High
      { codec: `avc1.4D00${level}`, avc: { format: "annexb" } }, // Main
      { codec: `avc1.42E0${level}`, avc: { format: "annexb" } }, // Constrained Baseline
      { codec: "vp8" },
    ];
  }

  async function pickEncoderConfig(width, height, framerate, bitrate, wantLayers, contentHint) {
    for (const hw of ["prefer-hardware", "no-preference"]) {
      for (const base of codecsFor(width, height, framerate)) {
        for (const scalabilityMode of wantLayers ? ["L1T2", undefined] : [undefined]) {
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
    }
    throw new Error("This system can't encode video (no WebCodecs encoder).");
  }

  return { pickEncoderConfig };
})();

if (typeof module !== "undefined") module.exports = VideoCodecs;
